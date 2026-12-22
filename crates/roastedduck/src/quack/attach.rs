//! `ATTACH 'quack:…'` (`QuackAttach`).

use std::sync::Arc;

use roastedduck_ast::AttachInfo;
use roastedduck_common::{Error, Result, byte_format};
use roastedduck_planner::ClientContext;
use roastedduck_quack::uri::QuackUri;
use roastedduck_types::Value;

use super::catalog::QuackCatalog;
use super::client::{self, ClientConnection, Target};
use super::secret::{self, Fallback};
use super::{instance, is_bare_uri, scan};
use crate::attached::{AttachOptions, AttachedDatabase};

const PREFIX: &str = "quack:";
const DEFAULT_SERVER: &str = "quack:localhost";

/// Attaches the server at `path`, with or without the prefix `quack:`. Returns `None` when
/// `IF NOT EXISTS` finds the name taken.
pub(crate) fn attach(
    context: &Arc<ClientContext>,
    info: &AttachInfo,
    path: &[u8],
    options: &AttachOptions,
) -> Result<Option<Arc<AttachedDatabase>>> {
    let instance = instance(context)?;
    instance.databases.attach_quack(info, path, options, &instance, |native| {
        if options.read_only() {
            // Whole statements go to the server, so nothing here could hold back a change.
            return Err(Error::not_implemented(byte_format!(
                "READ_ONLY is not currently supported for Quack databases - attach \"{}\" without the READ_ONLY \
                 option, or with (READ_WRITE)",
                native.name()
            )));
        }
        let target = target(context, &String::from_utf8_lossy(path), &GivenOptions::new(options)?)?;
        QuackCatalog::new(native, ClientConnection::connect(context, target)?, context)
    })
}

/// The options of the statement that are for this storage.
#[derive(Default)]
struct GivenOptions<'a> {
    token: Option<&'a Value>,
    secret: Option<&'a Value>,
    disable_ssl: Option<&'a Value>,
    ssl_fingerprint: Option<&'a Value>,
    client_id: Option<&'a Value>,
    heartbeat_timeout: Option<&'a Value>,
}

impl<'a> GivenOptions<'a> {
    fn new(options: &'a AttachOptions) -> Result<Self> {
        let mut given = Self::default();
        for (name, value) in &options.kept {
            let option = match name.as_bytes() {
                b"token" => &mut given.token,
                b"secret" => &mut given.secret,
                b"disable_ssl" => &mut given.disable_ssl,
                b"ssl_fingerprint" => &mut given.ssl_fingerprint,
                b"client_id" => &mut given.client_id,
                b"heartbeat_timeout" => &mut given.heartbeat_timeout,
                _ => {
                    return Err(Error::binder(byte_format!(
                        "Unrecognized option for attach \"{name}\""
                    )));
                }
            };
            *option = Some(value);
        }
        if given.token.is_some() && given.secret.is_some() {
            return Err(Error::invalid_input(
                "Cannot specify both token and secret - the secret supplies the token",
            ));
        }
        Ok(given)
    }
}

fn target(context: &ClientContext, path: &str, options: &GivenOptions<'_>) -> Result<Target> {
    let path = if path.starts_with(PREFIX) {
        path.to_owned()
    } else {
        format!("{PREFIX}{path}")
    };
    // A secret that is named decides the token. An address without a server needs one that
    // says where to connect to. In all other cases the connection looks for a secret itself.
    let is_bare = is_bare_uri(&path);
    let secret = if options.secret.is_some() || is_bare && options.token.is_none() {
        let (scope, fallback) = if is_bare {
            (PREFIX, Fallback::MatchingOrOnly)
        } else {
            (path.as_str(), Fallback::Matching)
        };
        secret::find(context, options.secret, scope, fallback)?
    } else {
        None
    };
    let uri = if is_bare {
        let endpoint = secret.as_ref().map(secret::endpoint).transpose()?.flatten();
        endpoint.map_or_else(|| QuackUri::parse(DEFAULT_SERVER, false), Ok)?
    } else {
        QuackUri::parse(&path, false)?
    };
    let secret_fingerprint = match (&secret, options.ssl_fingerprint) {
        (Some(secret), None) => secret::ssl_fingerprint(secret)?.map(Value::varchar),
        _ => None,
    };
    let token = match (options.token, &secret) {
        (Some(token), _) => Some(token.to_varchar()?),
        (None, Some(secret)) => Some(secret::token(secret)?),
        (None, None) => None,
    };
    let client = &context.function_client;
    Ok(Target {
        uri: scan::secure(
            uri,
            options.disable_ssl.map(as_bool).transpose()?,
            options.ssl_fingerprint.or(secret_fingerprint.as_ref()),
        )?,
        token,
        client_id: client::client_id(client, options.client_id)?,
        heartbeat_timeout: client::heartbeat_timeout(client, options.heartbeat_timeout)?,
    })
}

fn as_bool(value: &Value) -> Result<bool> {
    use roastedduck_function::cast::ValueCast;
    let value = value.default_cast_as(&roastedduck_types::LogicalType::BOOLEAN)?;
    value
        .as_bool()
        .ok_or_else(|| Error::invalid_input("disable_ssl cannot be null"))
}
