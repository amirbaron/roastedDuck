//! How an attached database reaches its server: the connection string, and the tokens of
//! AWS's IAM that replace its password (`postgres_connection_string.cpp`, `postgres_aws.cpp`).
use crate::secrets::KeyValueSecret;
use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_function::cast::ValueCast;
use roastedduck_postgres::config::Parameters;
use roastedduck_postgres::conninfo::{explicit, is_clear, redacted};
use roastedduck_postgres::pool::Factory;
use roastedduck_postgres::{Driver, Session};
use roastedduck_types::{LogicalType, Value};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Instant;

use super::{identifier, literal};
use crate::secrets::postgres::{CONNECTION_OPTIONS, escape};

/// The name that the server shows for a connection without one. As a fallback it gives way
/// to that of the user and of the environment.
const DEFAULT_NAME: &str = "fallback_application_name=DuckDB";

fn text(secret: &KeyValueSecret, option: &str) -> Result<Option<String>> {
    let value = secret.map.get(option).filter(|value| !value.is_null());
    value.map(Value::to_varchar).transpose()
}

fn has_name(secret: &KeyValueSecret) -> bool {
    ["application_name", "fallback_application_name"]
        .into_iter()
        .any(|option| secret.map.get(option).is_some_and(|value| !value.is_null()))
}

fn names_application(connection_string: &str) -> Result<bool> {
    let options = explicit(connection_string).map_err(|error| {
        Error::invalid_input(format!(
            "Failed to parse connection string: \"{}\"",
            error.raw_message()
        ))
    })?;
    Ok(["application_name", "fallback_application_name"]
        .into_iter()
        .any(|option| options.get(option).is_some_and(|name| !name.is_empty())))
}

fn is_uri(connection_string: &str) -> bool {
    connection_string.starts_with("postgresql://") || connection_string.starts_with("postgres://")
}

fn add_name_to_uri(uri: &mut String) {
    let start = uri.find("://").map_or(0, |scheme| scheme + 3);
    // A question mark in the user info does not start the query.
    let start = match uri[start..].find(['@', '/']) {
        Some(end) if uri.as_bytes()[start + end] == b'@' => start + end + 1,
        _ => start,
    };
    match uri[start..].find('?') {
        None => uri.push('?'),
        Some(query) if start + query + 1 < uri.len() && !uri.ends_with('&') => uri.push('&'),
        Some(_) => {}
    }
    *uri += DEFAULT_NAME;
}

/// The options of a secret as a connection string, each with a space behind it.
fn secret_options(secret: &KeyValueSecret, options: impl Iterator<Item = &'static str>) -> Result<String> {
    let mut result = String::new();
    for option in options {
        if let Some(value) = text(secret, option)? {
            result += &format!("{option}={} ", escape(&value));
        }
    }
    Ok(result)
}

fn connection_string(secret: Option<&KeyValueSecret>, attach_path: &str) -> Result<String> {
    let mut path = attach_path.to_owned();
    let mut named = names_application(&path)?;
    let mut options = String::new();
    if let Some(secret) = secret {
        if let Some(mut uri) = text(secret, "uri")? {
            for option in CONNECTION_OPTIONS {
                if secret.map.get(*option).is_some_and(|value| !value.is_null()) {
                    return Err(Error::binder(format!(
                        "Options with name \"{option}\" cannot be specified when 'URI' option is specified"
                    )));
                }
            }
            if !attach_path.is_empty() {
                return Err(Error::binder(format!(
                    "ATTACH path must be empty when 'URI' option is specified, was: \"{attach_path}\""
                )));
            }
            if !names_application(&uri)? {
                add_name_to_uri(&mut uri);
            }
            return Ok(uri);
        }
        named |= has_name(secret);
        options = secret_options(secret, CONNECTION_OPTIONS.iter().copied())?;
    }
    if !named && is_uri(&path) {
        // libpq cannot read key/value pairs in front of a URI.
        add_name_to_uri(&mut path);
    } else if !named {
        if !options.ends_with(' ') {
            options.push(' ');
        }
        options += DEFAULT_NAME;
        options.push(' ');
    }
    Ok(options + &path)
}

/// The `rds` secret from which tokens are made. It was looked up when the database was
/// attached: a later look into every storage of secrets could need a connection to this very
/// database.
struct RdsTemplate {
    name: String,
    options: BTreeMap<String, Value>,
    /// The connection string without the password.
    connection_string: String,
    /// The age in seconds from which on a token is replaced.
    max_age: u64,
}

/// How long a token of AWS is valid, in seconds.
const TOKEN_LIFETIME: u64 = 900;

fn invalid_rds(message: &str) -> Error {
    Error::binder(format!(
        "Invalid AWS RDS IAM auth secret configuration: {message}"
    ))
}

fn configuration(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::InvalidConfiguration, message.into())
}

impl RdsTemplate {
    /// `find` looks up a secret by its name.
    fn of(
        secret: &KeyValueSecret,
        find: impl FnOnce(&str) -> Result<Option<KeyValueSecret>>,
    ) -> Result<Option<Self>> {
        let option =
            |name| Ok::<_, Error>(text(secret, name)?.map_or_else(String::new, |s| trimmed(&s).to_owned()));
        let name = option("aws_rds_secret")?;
        let max_age = option("aws_rds_token_max_age_seconds")?;
        if name.is_empty() {
            if !max_age.is_empty() {
                return Err(invalid_rds(
                    "'AWS_RDS_TOKEN_MAX_AGE_SECONDS' parameter can only be specified along with 'AWS_RDS_SECRET' parameter",
                ));
            }
            return Ok(None);
        }
        let longest = TOKEN_LIFETIME - 60;
        let max_age = if max_age.is_empty() {
            longest
        } else {
            let given = Value::varchar(max_age.as_str())
                .default_cast_as(&LogicalType::BIGINT)?
                .as_i64()
                .unwrap_or_default();
            u64::try_from(given)
                .ok()
                .filter(|age| *age <= longest)
                .ok_or_else(|| {
                    invalid_rds(&format!(
                        "'AWS_RDS_TOKEN_MAX_AGE_SECONDS' must be between 0 and {longest}, specified: {given}"
                    ))
                })?
        };
        if !option("password")?.is_empty() {
            return Err(invalid_rds(
                "'PASSWORD' parameters must not be specified - generated IAM token will be used instead of the password",
            ));
        }
        let template = find(&name)?
            .ok_or_else(|| configuration(format!("Specified RDS secret with name: \"{name}\" not found")))?;
        let options = CONNECTION_OPTIONS
            .iter()
            .copied()
            .filter(|option| !matches!(*option, "password" | "passfile"));
        let mut connection_string = secret_options(secret, options)?;
        if !has_name(secret) {
            if !connection_string.ends_with(' ') {
                connection_string.push(' ');
            }
            connection_string += DEFAULT_NAME;
            connection_string.push(' ');
        }
        Ok(Some(Self {
            name,
            options: template.map,
            connection_string,
            max_age,
        }))
    }

    /// Lets the `aws` extension make a token, with a temporary secret.
    fn token(&self, instance: &Weak<crate::database::DatabaseInstance>, attached: &str) -> Result<String> {
        let database = crate::Database::from_instance(instance)
            .ok_or_else(|| Error::internal("Postgres token generation after shutdown"))?;
        let mut connection = database.connect()?;
        run(&mut connection, "LOAD aws")?;
        run(&mut connection, "BEGIN TRANSACTION")?;
        let token = self.token_in_transaction(&mut connection, attached);
        // Whether this works does not matter to the one who waits for the token.
        let _ = connection.query("ROLLBACK");
        token
    }

    fn token_in_transaction(&self, connection: &mut crate::Connection, attached: &str) -> Result<String> {
        let name = format!("{}_{attached}_postgres_temp", self.name);
        let mut sql = format!(
            "CREATE OR REPLACE TEMPORARY SECRET {} (\n  TYPE rds,\n  PROVIDER credential_chain,\n",
            identifier(&name)
        );
        for (option, value) in &self.options {
            let value = String::from_utf8(value.to_sql_string().as_bytes().to_vec())
                .map_err(|_| Error::invalid_input("Invalid UTF-8 in RDS template"))?;
            sql += &format!("  {option} {value},\n");
        }
        sql += &format!("  RDS_TEMPLATE_SECRET_NAME {}\n)", literal(&self.name));
        connection.query(&sql).map_err(|error| {
            let kind = error.kind().display_name().to_ascii_uppercase().replace(' ', "_");
            configuration(format!(
                "Error generating RDS IAM token, type: {kind}, error creating RDS secret from template: {}",
                self.name
            ))
        })?;
        // Only the storage of temporary secrets is searched: that of this database could need
        // the connection for which the token is.
        let secret = connection.in_query_scope(|connection| {
            let transaction = connection.current_transaction();
            connection
                .database()
                .instance()
                .secrets
                .get_secret_by_name(&name, Some("memory"), &transaction)
        });
        let _ = connection.query(format!("DROP TEMPORARY SECRET {} FROM memory", identifier(&name)));
        let secret = secret?
            .ok_or_else(|| configuration(format!("Specified RDS secret with name: \"{name}\" not found")))?;
        let token = text(&secret.secret, "session_token")?.unwrap_or_default();
        if !token.contains("X-Amz-Algorithm") {
            return Err(configuration(format!(
                "Unable to generate RDS IAM token for secret with name: \"{}\"",
                self.name
            )));
        }
        Ok(token)
    }
}

/// `StringUtil::Trim`.
fn trimmed(value: &str) -> &str {
    value.trim_matches([' ', '\t', '\n', '\r', '\x0b', '\x0c'])
}

fn run(connection: &mut crate::Connection, sql: &str) -> Result<()> {
    connection
        .query(sql)
        .map(drop)
        .map_err(|error| configuration(format!("Error generating RDS IAM token: {error}")))
}

/// The server of an attached database.
pub(crate) struct Endpoint {
    attach_path: String,
    attached: String,
    instance: Weak<crate::database::DatabaseInstance>,
    template: Option<RdsTemplate>,
    state: Mutex<State>,
}

struct State {
    connection_string: String,
    /// When the token in the connection string was made.
    token_made: Option<Instant>,
}

impl std::fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The other fields hold passwords and keys.
        f.debug_struct("Endpoint")
            .field("attached", &self.attached)
            .field("attach_path", &redacted(&self.attach_path))
            .finish_non_exhaustive()
    }
}

impl Endpoint {
    pub fn new(
        instance: Weak<crate::database::DatabaseInstance>,
        attached: &str,
        attach_path: &str,
        secret: Option<&KeyValueSecret>,
        find: impl FnOnce(&str) -> Result<Option<KeyValueSecret>>,
    ) -> Result<Arc<Self>> {
        let template = match secret {
            Some(secret) => RdsTemplate::of(secret, find)?,
            None => None,
        };
        let connection_string = if template.is_some() {
            String::new()
        } else {
            connection_string(secret, attach_path)?
        };
        Ok(Arc::new(Self {
            attach_path: attach_path.to_owned(),
            attached: attached.to_owned(),
            instance,
            template,
            state: Mutex::new(State {
                connection_string,
                token_made: None,
            }),
        }))
    }

    /// The connection string, with a new token if the last one is too old.
    fn connection_string(&self) -> Result<String> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(template) = &self.template {
            let now = Instant::now();
            let expired = state
                .token_made
                .is_none_or(|made| now.duration_since(made).as_secs() > template.max_age);
            if expired {
                let token = template.token(&self.instance, &self.attached)?;
                state.connection_string = format!(
                    "{}password={} {}",
                    template.connection_string,
                    escape(&token),
                    self.attach_path
                );
                state.token_made = Some(now);
            }
        }
        Ok(state.connection_string.clone())
    }

    /// The address as a prompt shows it, from what the connection string says of it.
    pub fn display_name(&self) -> String {
        let state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        // A password can hold what looks like another option.
        let shown = redacted(&state.connection_string);
        let option = |name: &str| {
            let mut found = "";
            for pair in shown.split(' ') {
                if let Some((key, value)) = pair.split_once('=')
                    && key == name
                {
                    found = value;
                }
            }
            found
        };
        let (host, port) = (option("host"), option("port"));
        let port = if port.is_empty() {
            String::new()
        } else {
            format!(":{port}")
        };
        format!("postgres://{host}{port}")
    }

    fn connect(&self, driver: &Driver) -> Result<Session> {
        let connection_string = self.connection_string()?;
        let parameters = Parameters::parse(&connection_string)?;
        driver.connect(&parameters).map_err(|error| match error.kind() {
            // The error can have a part of the password that was taken for a host or a port.
            ErrorKind::Io if !is_clear(&connection_string) => Error::new(
                ErrorKind::Io,
                "Unable to connect to Postgres: the connection string is not clear. A \"/\", \"?\" or \"@\" in a password has to be percent-encoded.",
            ),
            ErrorKind::Io => Error::new(
                ErrorKind::Io,
                format!(
                    "Unable to connect to Postgres at \"{}\": {}",
                    redacted(&self.attach_path),
                    error.raw_message()
                ),
            ),
            _ => error,
        })
    }

    pub fn factory(self: &Arc<Self>) -> Result<Factory> {
        let endpoint = self.clone();
        let driver = Driver::new()?;
        Ok(Arc::new(move || endpoint.connect(&driver)))
    }
}

/// Runs `call`, which can connect, with the token that the client has set.
pub(crate) fn with_oauth<T>(
    client: &roastedduck_function::FunctionClient,
    call: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let token = super::settings::text(client, "pg_oauth_token")?;
    roastedduck_postgres::oauth::with_token(token.as_deref(), call)
}

#[cfg(test)]
mod tests {
    use super::connection_string;

    #[test]
    fn a_connection_is_named_unless_the_user_names_it() {
        let named = |path| connection_string(None, path).unwrap();
        assert_eq!(named("dbname=x"), " fallback_application_name=DuckDB dbname=x");
        assert_eq!(named("application_name=me"), "application_name=me");
        assert_eq!(
            named("postgres://h/db"),
            "postgres://h/db?fallback_application_name=DuckDB"
        );
        assert_eq!(
            named("postgresql://u?:p@h/db?sslmode=disable"),
            "postgresql://u?:p@h/db?sslmode=disable&fallback_application_name=DuckDB"
        );
    }

    #[test]
    fn a_connection_string_has_to_be_well_formed() {
        assert_eq!(
            connection_string(None, "nonsense").unwrap_err().raw_message(),
            "Failed to parse connection string: \"missing \"=\" after \"nonsense\" in connection info string\n\""
        );
    }
}
