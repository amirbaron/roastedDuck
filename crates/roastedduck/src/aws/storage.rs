//! What `ATTACH` can reach with an identity of AWS: databases of RDS and Redshift, which are attached
//! as the Postgres servers they are, and whatever an ARN names.

use std::sync::Arc;
use std::time::SystemTime;

use roastedduck_ast::AttachInfo;
use roastedduck_aws::api::redshift::{DbCredentials, Redshift, RedshiftServerless};
use roastedduck_aws::api::{Access, CallError, rds};
use roastedduck_common::{ByteString, Error, ErrorKind, Result};
use roastedduck_planner::ClientContext;
use roastedduck_types::{LogicalType, Value};

use super::client;
use super::identity;
use super::secret::configuration_error;
use crate::secrets::KeyValueSecret;

const ARN_PREFIX: &str = "arn:";
const RDS_RESOURCE_PREFIX: &str = "db:";
const NAMESPACE_RESOURCE_PREFIX: &str = "namespace:";
/// The database that every server with an engine of Postgres has.
const DEFAULT_DATABASE: &str = "postgres";
/// The host whose repository has the extensions that AWS publishes itself.
const HOST: &str = "aws.amazon.com";

/// The storage types of the extension.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum StorageType {
    /// Any resource, by its ARN.
    Arn,
    Rds,
    /// Redshift over the protocol of Postgres.
    RedshiftPostgres,
    Published(PublishedExtension),
}

impl StorageType {
    pub fn of(db_type: &[u8]) -> Option<Self> {
        Some(match db_type {
            b"arn" => Self::Arn,
            b"rds" => Self::Rds,
            b"redshift_postgres" => Self::RedshiftPostgres,
            b"redshift" => Self::Published(PublishedExtension::Redshift),
            b"athena" => Self::Published(PublishedExtension::Athena),
            _ => return None,
        })
    }
}

/// An extension from the repository of AWS, which has the storage type of its name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PublishedExtension {
    Redshift,
    Athena,
}

impl PublishedExtension {
    pub const HOST: &str = HOST;

    pub const fn name(self) -> &'static str {
        match self {
            Self::Redshift => "redshift",
            Self::Athena => "athena",
        }
    }

    /// `HostExtension::RequireRepositoryIsTheHost`: anybody can call a repository like the host, but
    /// only the one that the host itself described has its keys.
    pub fn require_own_repository(
        self,
        path: &str,
        repositories: &crate::extension_repositories::Settings,
    ) -> Result<()> {
        let stored = crate::extension_repositories::try_get_repository(repositories, HOST)?;
        match stored {
            Some(repository) if repository.host != HOST => Err(Error::new(
                ErrorKind::Permission,
                format!(
                    "Attaching '{path}' through the '{}' extension from {HOST} is refused: the extension repository named '{HOST}' was added with a prefix ('{}'), not resolved from the host, so its signing keys are not the host's. Drop it and run `CREATE EXTENSION REPOSITORY {HOST};` to add the host's own repository",
                    self.name(),
                    repository.path
                ),
            )),
            _ => Ok(()),
        }
    }

    pub fn not_installed(self, path: &str) -> Error {
        let name = self.name();
        let alternative = match self {
            Self::Redshift => {
                ", or use TYPE redshift_postgres for the Postgres-based attach of this extension"
            }
            Self::Athena => "",
        };
        Error::new(
            ErrorKind::MissingExtension,
            format!(
                "Attaching '{path}' requires the '{name}' extension from {HOST}, which is not installed. Run `INSTALL {name} FROM {HOST};` first (and `CREATE EXTENSION REPOSITORY {HOST};` if that repository was not added yet){alternative}"
            ),
        )
    }

    pub fn without_storage(self, path: &str) -> Error {
        let name = self.name();
        configuration_error(format!(
            "The '{name}' extension from {HOST} was loaded but did not register a '{name}' storage type, so '{path}' cannot be attached through it"
        ))
    }
}

/// The name of a resource (`ParsedArn`). The parts after the service may be left out.
#[derive(Debug)]
struct Arn<'a> {
    raw: &'a str,
    service: String,
    region: &'a str,
    account: &'a str,
    resource: &'a str,
}

impl<'a> Arn<'a> {
    fn is_arn(path: &str) -> bool {
        path.get(..ARN_PREFIX.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(ARN_PREFIX))
    }

    fn parse(raw: &'a str) -> Result<Self> {
        let mut parts = raw.splitn(6, ':');
        let mut part = || parts.next();
        let (Some("arn"), Some(partition), Some(service)) = (part(), part(), part()) else {
            return Err(Error::invalid_input(format!(
                "Expected an AWS ARN of the form 'arn:<partition>:<service>:<region>:<account>:<resource>', got '{raw}'"
            )));
        };
        if partition.is_empty() {
            return Err(Error::invalid_input("Invalid PARTITION Section of ARN: ''"));
        }
        let mut optional = || part().unwrap_or_default();
        Ok(Self {
            raw,
            service: service.to_ascii_lowercase(),
            region: optional(),
            account: optional(),
            resource: optional(),
        })
    }
}

/// The storage type for a resource, with the options that its ARN gives (`ArnServices`). A type of
/// another extension has its name.
#[derive(Debug)]
pub(crate) enum ArnTarget {
    Own(StorageType),
    Iceberg(AttachInfo),
}

pub(crate) fn arn_target(info: &AttachInfo) -> Result<ArnTarget> {
    const ICEBERG_ENDPOINT: &str = "endpoint_type";
    let path = String::from_utf8_lossy(info.path.as_bytes());
    let arn = Arn::parse(&path)?;
    Ok(ArnTarget::Own(match arn.service.as_str() {
        "athena" => StorageType::Published(PublishedExtension::Athena),
        "rds" => StorageType::Rds,
        "redshift" | "redshift-serverless" => StorageType::Published(PublishedExtension::Redshift),
        "s3tables" => {
            let mut info = info.clone();
            if take(&mut info, &[ICEBERG_ENDPOINT]).is_some() {
                return Err(Error::invalid_input(format!(
                    "ATTACH option '{ICEBERG_ENDPOINT}' is derived from the ARN and cannot be set explicitly"
                )));
            }
            info.options
                .insert(ICEBERG_ENDPOINT.into(), Value::varchar("s3_tables"));
            return Ok(ArnTarget::Iceberg(info));
        }
        service => {
            return Err(Error::not_implemented(format!(
                "ATTACH of AWS ARN service '{service}' is not supported. Supported options are: athena, rds, redshift, redshift-serverless, s3tables"
            )));
        }
    }))
}

/// Removes the options with one of the names, and returns the last one.
fn take(info: &mut AttachInfo, names: &[&str]) -> Option<Value> {
    let given: Vec<ByteString> = info
        .options
        .keys()
        .filter(|key| {
            names
                .iter()
                .any(|name| key.as_bytes().eq_ignore_ascii_case(name.as_bytes()))
        })
        .cloned()
        .collect();
    given.iter().filter_map(|name| info.options.remove(name)).last()
}

/// Like [`take`], for the text of the option. It is empty if the option is not given.
fn take_text(info: &mut AttachInfo, names: &[&str]) -> Result<String> {
    take(info, names).map_or_else(|| Ok(String::new()), |value| value.to_varchar())
}

/// The number that a text starts with (`std::stoi`).
fn leading_number(text: &str) -> Option<i32> {
    let text = text.trim_start_matches([' ', '\t', '\n', '\u{b}', '\u{c}', '\r']);
    let sign = usize::from(text.starts_with(['+', '-']));
    let digits = text[sign..].bytes().take_while(u8::is_ascii_digit).count();
    text[..sign + digits].parse().ok()
}

fn region_is_derived() -> Error {
    Error::invalid_input("ATTACH option 'region' is derived from the ARN and cannot be set explicitly")
}

fn escaped(value: &str) -> String {
    value.replace('\\', "\\\\").replace('\'', "\\'")
}

/// A value of a connection string (`EscapeConnectionValue`).
fn quoted(value: &str) -> String {
    format!("'{}'", escaped(value))
}

/// The first text that is not empty.
fn first(texts: [&str; 2]) -> String {
    let [first, second] = texts;
    if first.is_empty() { second } else { first }.to_owned()
}

/// The error of a request; `describe` gets what AWS says about it.
fn request_error(error: CallError, describe: impl FnOnce(&str) -> String) -> Error {
    match error {
        CallError::Interrupted => Error::new(ErrorKind::Interrupt, "Interrupted!"),
        CallError::Failed(error) => configuration_error(describe(&error.message)),
    }
}

/// A statement that attaches the server which another one named, for the Postgres extension.
pub(crate) struct PostgresAttach {
    pub info: AttachInfo,
    server: Server,
    password: String,
}

#[derive(Debug)]
enum Server {
    Rds { instance: String, user: String },
    Redshift { cluster: String },
}

/// Where a server is, and who logs in.
struct Login<'a> {
    host: &'a str,
    port: &'a str,
    user: &'a str,
    password: String,
    /// Empty for the server's default.
    database: &'a str,
}

impl PostgresAttach {
    fn new(mut info: AttachInfo, server: Server, login: Login<'_>, secret: &KeyValueSecret) -> Self {
        // Neither service takes a password over a connection that is not encrypted.
        let mut path = format!(
            "host={} port={} user={} password={} sslmode='require'",
            quoted(login.host),
            quoted(login.port),
            quoted(login.user),
            quoted(&login.password)
        );
        if !login.database.is_empty() {
            path += " dbname=";
            path += &quoted(login.database);
        }
        info.path = path.into();
        let name = match &server {
            Server::Rds { instance, .. } => instance,
            Server::Redshift { cluster } => cluster,
        };
        // The connection string has the password, so the database is shown by this name.
        info.options
            .insert("connect_display".into(), Value::varchar(name));
        // Without the name of a secret the default one of Postgres would change the connection. An
        // identity of AWS has none of the fields that are looked up in it.
        take(&mut info, &["secret"]);
        let secret = Value::bytes(LogicalType::VARCHAR, secret.name.as_bytes());
        info.options.insert("secret".into(), secret);
        Self {
            info,
            server,
            password: login.password,
        }
    }

    /// Puts an error of the Postgres extension in words (`PostgresAttachErrorMessage`).
    pub fn error(&self, error: Error) -> Error {
        if error.kind() == ErrorKind::Interrupt {
            return error;
        }
        let mut message = error.raw_message().into_owned();
        if !self.password.is_empty() {
            // The connection string has it with escapes.
            message = message.replace(&escaped(&self.password), "...");
            message = message.replace(&self.password, "...");
        }
        // The Postgres extension has hidden it already, in its own way.
        message = message.replace("password=redacted", "password='...'");
        // What the server says starts with this. The connection string is in front of it.
        if let Some(start) = message.find("FATAL:") {
            message.drain(..start);
        }
        let message = match &self.server {
            Server::Redshift { cluster } => {
                format!("Unable to connect to Redshift cluster '{cluster}': {message}")
            }
            Server::Rds { instance, user } => {
                let hint = if message.contains("password authentication failed") {
                    format!(
                        "\nCheck that user '{user}' exists on the instance and has rds_iam privileges (`GRANT rds_iam TO \"{user}\";`, run as the master user).\nThe AWS identity behind the secret must also be allowed 'rds-db:connect' privileges as that user."
                    )
                } else {
                    String::new()
                };
                format!("Unable to connect to RDS instance '{instance}': {message}{hint}")
            }
        };
        Error::new(ErrorKind::Io, message)
    }
}

/// Finds the server of a statement with the type `rds` or `redshift_postgres` and gets a password
/// for it. `load_postgres` loads the extension that attaches it.
pub(crate) fn postgres_attach(
    storage: StorageType,
    context: &Arc<ClientContext>,
    info: &AttachInfo,
    load_postgres: impl FnOnce() -> Result<()>,
) -> Result<PostgresAttach> {
    let service = if storage == StorageType::Rds {
        "RDS"
    } else {
        "Redshift"
    };
    if !roastedduck_function::file_system::external_access_enabled() {
        return Err(Error::new(
            ErrorKind::Permission,
            format!("Attaching {service} databases is disabled through configuration"),
        ));
    }
    let mut info = info.clone();
    take(&mut info, &["type"]);
    if storage == StorageType::Rds {
        attach_rds(context, info, load_postgres)
    } else {
        attach_redshift(context, info, load_postgres)
    }
}

/// `RdsAttach`
fn attach_rds(
    context: &ClientContext,
    mut info: AttachInfo,
    load_postgres: impl FnOnce() -> Result<()>,
) -> Result<PostgresAttach> {
    let secret = named_secret(&info)?;
    let given_region = take_text(&mut info, &["region"])?;
    let given_database = take_text(&mut info, &["database", "dbname"])?;
    let given_host = take_text(&mut info, &["host"])?;
    let given_port = take_text(&mut info, &["port"])?;
    let given_user = take_text(&mut info, &["user"])?;

    let path = String::from_utf8_lossy(info.path.as_bytes()).into_owned();
    let (instance_id, arn_region) = if Arn::is_arn(&path) {
        let arn = Arn::parse(&path)?;
        let id = arn
            .resource
            .strip_prefix(RDS_RESOURCE_PREFIX)
            .filter(|id| arn.service == "rds" && !id.is_empty())
            .ok_or_else(|| {
                Error::invalid_input(format!(
                    "Expected an RDS DB instance ARN with a resource of the form 'db:<instance-id>', got '{path}'"
                ))
            })?;
        if arn.region.is_empty() {
            return Err(Error::invalid_input(format!(
                "RDS DB instance ARN '{path}' does not specify a region"
            )));
        }
        if !given_region.is_empty() {
            return Err(region_is_derived());
        }
        (id, arn.region)
    } else {
        (path.as_str(), "")
    };
    if instance_id.is_empty() {
        return Err(Error::binder(
            "No RDS DB instance identifier given. Pass it as the ATTACH path, e.g. ATTACH '<db-instance-id>' AS db (TYPE rds)",
        ));
    }

    let secret = identity::find(context, &secret)?;
    let given_region = first([arn_region, &given_region]);
    let region = region(&given_region, &secret)?.ok_or_else(|| {
        configuration_error(
            "No AWS region found for the RDS instance. Pass it to ATTACH, e.g. ATTACH '<db-instance-id>' AS db (TYPE rds, REGION '<region>'), set it on the secret, or configure the AWS_REGION environment variable",
        )
    })?;
    let credentials = identity::credentials(&secret, "RDS")?;
    let access = client::access(context, credentials.clone())?;
    let instance = rds::describe_db_instance(&access, &region, instance_id)
        .map_err(|error| {
            request_error(error, |message| {
                format!(
                    "DescribeDBInstances failed for RDS instance '{instance_id}' in region '{region}': {message}"
                )
            })
        })?
        .ok_or_else(|| {
            configuration_error(format!(
                "No RDS instance named '{instance_id}' found in region '{region}'"
            ))
        })?;
    if instance.address.is_empty() {
        return Err(configuration_error(format!(
            "RDS instance '{instance_id}' has no endpoint to connect to (instance status: '{}')",
            instance.status
        )));
    }
    let is_postgres = ["postgres", "aurora-postgresql"]
        .iter()
        .any(|engine| instance.engine.eq_ignore_ascii_case(engine));
    if !is_postgres {
        return Err(Error::not_implemented(format!(
            "RDS instance '{instance_id}' runs the '{}' engine, which cannot be attached. Only the Postgres engines ('postgres', 'aurora-postgresql') are supported",
            instance.engine
        )));
    }
    load_postgres()?;

    let host = first([&given_host, &instance.address]);
    let database = first([&given_database, &instance.database]);
    let database = first([&database, DEFAULT_DATABASE]);
    let port = if given_port.is_empty() {
        instance.port
    } else {
        leading_number(&given_port)
            .ok_or_else(|| Error::invalid_input(format!("'PORT' must be an integer, got '{given_port}'")))?
    };
    // The password is for a user that exists. Only the master user is known.
    let user = first([&given_user, &instance.master_user]);
    if user.is_empty() {
        return Err(configuration_error(format!(
            "No database user to connect to RDS instance '{instance_id}' as, and the instance reports no master username. Pass one to ATTACH, e.g. ATTACH '{instance_id}' AS db (TYPE rds, USER '<db-user>')"
        )));
    }
    // Otherwise the server would only say that the password is wrong.
    if !instance.iam_authentication {
        return Err(configuration_error(format!(
            "RDS instance '{instance_id}' does not have IAM database authentication enabled, so its AWS identity cannot be used to log in. Enable it on the instance (`aws rds modify-db-instance --db-instance-identifier {instance_id} --enable-iam-database-authentication`) and grant the 'rds_iam' role to database user '{user}'"
        )));
    }
    let port = port.to_string();
    let password = roastedduck_aws::rds_auth_token(
        &credentials,
        &user,
        &host,
        &port,
        &region,
        SystemTime::now(),
    )
    .map_err(|error| {
        configuration_error(format!(
            "Could not generate an RDS IAM authentication token for user '{user}' on '{host}': {error}"
        ))
    })?;
    let server = Server::Rds {
        instance: instance_id.to_owned(),
        user: user.clone(),
    };
    let login = Login {
        host: &host,
        port: &port,
        user: &user,
        password,
        database: &database,
    };
    Ok(PostgresAttach::new(info, server, login, &secret))
}

/// The secret that a statement names, or an empty text.
fn named_secret(info: &AttachInfo) -> Result<String> {
    take_text(&mut info.clone(), &["secret"])
}

/// The region of a server that no ARN names. The one of a secret may be meant for buckets, so the
/// statement's own goes first.
fn region(given: &str, secret: &KeyValueSecret) -> Result<Option<String>> {
    let given = first([given, &identity::field(secret, "region")?]);
    let region = super::secret::region(&given, "")?;
    Ok(Some(region).filter(|region| !region.is_empty()))
}

/// What a statement names as its Redshift database (`RedshiftAttachTarget`).
#[derive(Debug)]
enum RedshiftTarget {
    Cluster(String),
    /// The resource of the ARN, with its prefix.
    Namespace(String),
    ServerlessWorkgroup(String),
    ServerlessNamespace(String),
}

/// `GetRedshiftTarget`, for a path that is an ARN.
fn redshift_target(arn: &Arn<'_>) -> Result<RedshiftTarget> {
    let raw = arn.raw;
    let kind = match arn.service.as_str() {
        "redshift" => "Redshift namespace",
        "redshift-serverless" => "Redshift Serverless",
        _ => {
            return Err(Error::invalid_input(format!(
                "Expected a Redshift ARN (service 'redshift' or 'redshift-serverless'), got '{raw}'"
            )));
        }
    };
    for (part, name) in [(arn.region, "a region"), (arn.account, "an account ID")] {
        if part.is_empty() {
            return Err(Error::invalid_input(format!(
                "{kind} ARN '{raw}' does not specify {name}"
            )));
        }
    }
    if arn.service == "redshift" {
        return match arn.resource.strip_prefix(NAMESPACE_RESOURCE_PREFIX) {
            Some(id) if !id.is_empty() => Ok(RedshiftTarget::Namespace(arn.resource.to_owned())),
            _ => Err(Error::invalid_input(format!(
                "Expected a Redshift namespace ARN with a resource of the form 'namespace:<namespace-id>', got '{raw}'"
            ))),
        };
    }
    match arn.resource.split_once('/') {
        Some(("workgroup", id)) if !id.is_empty() && !id.contains('/') => {
            Ok(RedshiftTarget::ServerlessWorkgroup(id.to_owned()))
        }
        Some(("namespace", id)) if !id.is_empty() && !id.contains('/') => {
            Ok(RedshiftTarget::ServerlessNamespace(id.to_owned()))
        }
        _ => Err(Error::invalid_input(format!(
            "Expected a Redshift Serverless ARN with a resource of the form 'workgroup/<workgroup-id>' or 'namespace/<namespace-id>', got '{raw}'"
        ))),
    }
}

/// How to reach a database of Redshift. An empty text is not known yet.
#[derive(Debug)]
struct RedshiftConnection {
    host: String,
    port: String,
    database: String,
}

impl RedshiftConnection {
    fn is_complete(&self) -> bool {
        !self.host.is_empty() && !self.port.is_empty() && !self.database.is_empty()
    }

    /// `FillMissingConnectionOptions`: what the statement says goes first.
    fn fill(&mut self, address: &str, port: i32, database: &str) {
        self.host = first([&self.host, address]);
        self.port = first([&self.port, &port.to_string()]);
        self.database = first([&self.database, database]);
    }
}

/// `RedshiftAttach`
fn attach_redshift(
    context: &ClientContext,
    mut info: AttachInfo,
    load_postgres: impl FnOnce() -> Result<()>,
) -> Result<PostgresAttach> {
    let secret = named_secret(&info)?;
    let given_region = take_text(&mut info, &["region"])?;
    let mut connection = RedshiftConnection {
        host: take_text(&mut info, &["host"])?,
        port: take_text(&mut info, &["port"])?,
        database: take_text(&mut info, &["database", "dbname"])?,
    };
    let seconds = match take(&mut info, &["duration_seconds"]) {
        None => 0,
        Some(seconds) => {
            let text = seconds.to_varchar()?;
            leading_number(&text).ok_or_else(|| {
                Error::invalid_input(format!("'DURATION_SECONDS' must be an integer, got '{text}'"))
            })?
        }
    };
    // They are the parts of an ARN, which is given as a whole.
    for name in ["account_id", "resource", "resource_type"] {
        if !take_text(&mut info, &[name])?.is_empty() {
            return Err(Error::invalid_input(
                "Redshift ARN options cannot be set directly",
            ));
        }
    }

    let path = String::from_utf8_lossy(info.path.as_bytes()).into_owned();
    let arn = Arn::is_arn(&path).then(|| Arn::parse(&path)).transpose()?;
    let target = match &arn {
        Some(_) if !given_region.is_empty() => return Err(region_is_derived()),
        Some(arn) => redshift_target(arn)?,
        None => RedshiftTarget::Cluster(path.clone()),
    };
    if path.is_empty() {
        return Err(Error::binder(
            "No Redshift cluster identifier given. Pass it as the ATTACH path, e.g. ATTACH '<cluster-id>' AS db (TYPE redshift_postgres)",
        ));
    }
    let secret = identity::find(context, &secret)?;
    let (region, account) = if let Some(arn) = &arn {
        (arn.region.to_owned(), arn.account)
    } else {
        let region = region(&given_region, &secret)?.ok_or_else(|| {
            configuration_error(
                "No AWS region found for the Redshift cluster. Pass it to ATTACH, e.g. ATTACH '<cluster-id>' AS db (TYPE redshift_postgres, REGION '<region>'), set it on the secret, or configure the AWS_REGION environment variable",
            )
        })?;
        (region, "")
    };
    load_postgres()?;

    let credentials = identity::credentials(&secret, "Redshift")?;
    let access = client::access(context, credentials)?;
    let warehouse = Warehouse {
        access: &access,
        region: &region,
        account,
    };
    let (cluster, credentials) = match target {
        RedshiftTarget::ServerlessWorkgroup(id) => {
            warehouse.serverless(&id, false, &mut connection, seconds)?
        }
        RedshiftTarget::ServerlessNamespace(id) => {
            warehouse.serverless(&id, true, &mut connection, seconds)?
        }
        RedshiftTarget::Namespace(resource) => {
            let cluster = warehouse.cluster_of_namespace(&resource)?;
            let credentials = warehouse.provisioned(&cluster, &mut connection, seconds)?;
            (cluster, credentials)
        }
        RedshiftTarget::Cluster(cluster) => {
            let credentials = warehouse.provisioned(&cluster, &mut connection, seconds)?;
            (cluster, credentials)
        }
    };
    let login = Login {
        host: &connection.host,
        port: &connection.port,
        user: &credentials.user,
        password: credentials.password,
        database: &connection.database,
    };
    Ok(PostgresAttach::new(
        info,
        Server::Redshift { cluster },
        login,
        &secret,
    ))
}

/// The databases of Redshift in a region that an identity can see.
struct Warehouse<'a> {
    access: &'a Access,
    region: &'a str,
    /// The account that the ARN names, or an empty text without one.
    account: &'a str,
}

impl Warehouse<'_> {
    /// `ClusterIdentifierFromNamespace`
    fn cluster_of_namespace(&self, resource: &str) -> Result<String> {
        let Self { region, account, .. } = self;
        let suffix = format!(":{account}:{resource}");
        let cluster = Redshift::new(self.access, region)
            .find_cluster(None, |cluster| cluster.namespace_arn.ends_with(&suffix))
            .map_err(|error| {
                request_error(error, |message| {
                    format!(
                        "DescribeClusters failed while resolving Redshift namespace '{resource}' in account '{account}' and region '{region}': {message}"
                    )
                })
            })?;
        let cluster = cluster.ok_or_else(|| {
            configuration_error(format!(
                "No Redshift cluster found for namespace '{resource}' in account '{account}' and region '{region}'"
            ))
        })?;
        Ok(cluster.identifier)
    }

    /// Completes the connection to a cluster and gets a password for it.
    fn provisioned(
        &self,
        cluster: &str,
        connection: &mut RedshiftConnection,
        seconds: i32,
    ) -> Result<DbCredentials> {
        let region = self.region;
        let redshift = Redshift::new(self.access, region);
        // Without a question the identity needs no right to ask it.
        if !connection.is_complete() {
            let found = redshift
                .find_cluster(Some(cluster), |_| true)
                .map_err(|error| {
                    request_error(error, |message| {
                        format!(
                            "DescribeClusters failed for Redshift cluster '{cluster}' in region '{region}': {message}"
                        )
                    })
                })?
                .ok_or_else(|| {
                    configuration_error(format!(
                        "No Redshift cluster named '{cluster}' found in region '{region}'"
                    ))
                })?;
            if found.address.is_empty() {
                return Err(configuration_error(format!(
                    "Redshift cluster '{cluster}' has no endpoint to connect to (cluster status: '{}')",
                    found.status
                )));
            }
            connection.fill(&found.address, found.port, &found.database);
        }
        redshift
            .cluster_credentials(cluster, &connection.database, seconds)
            .map_err(|error| {
                request_error(error, |message| {
                    format!("GetClusterCredentialsWithIAM failed for Redshift cluster '{cluster}': {message}")
                })
            })
    }

    /// Completes the connection to a serverless workgroup, or to the one of a namespace, and returns
    /// the name of the workgroup and a password (`RedshiftServerless::ResolveTarget`).
    fn serverless(
        &self,
        id: &str,
        is_namespace: bool,
        connection: &mut RedshiftConnection,
        seconds: i32,
    ) -> Result<(String, DbCredentials)> {
        let Self { region, account, .. } = self;
        let serverless = RedshiftServerless::new(self.access, region);
        let (namespace, workgroup) = if is_namespace {
            let namespace = serverless
                .find_namespace(|namespace| namespace.id == id)
                .map_err(|error| {
                    request_error(error, |message| {
                        format!(
                            "ListNamespaces failed while resolving Redshift Serverless namespace '{id}' in account '{account}' and region '{region}': {message}"
                        )
                    })
                })?
                .ok_or_else(|| self.not_found("namespace", id))?;
            self.require_owner(&namespace.arn, "namespace", id)?;
            let name = &namespace.name;
            let workgroup = serverless
                .find_workgroup(|workgroup| workgroup.namespace == *name)
                .map_err(|error| {
                    request_error(error, |message| {
                        format!(
                            "ListWorkgroups failed while resolving Redshift Serverless namespace '{name}' in region '{region}': {message}"
                        )
                    })
                })?
                .ok_or_else(|| {
                    configuration_error(format!(
                        "Redshift Serverless namespace '{name}' has no associated workgroup in region '{region}'"
                    ))
                })?;
            (namespace, workgroup)
        } else {
            let workgroup = serverless
                .find_workgroup(|workgroup| workgroup.id == id)
                .map_err(|error| {
                    request_error(error, |message| {
                        format!(
                            "ListWorkgroups failed while resolving Redshift Serverless target in account '{account}' and region '{region}': {message}"
                        )
                    })
                })?
                .ok_or_else(|| self.not_found("workgroup", id))?;
            self.require_owner(&workgroup.arn, "workgroup", id)?;
            let name = &workgroup.namespace;
            let namespace = serverless.namespace(name).map_err(|error| {
                request_error(error, |message| {
                    format!(
                        "GetNamespace failed for Redshift Serverless namespace '{name}' in region '{region}': {message}"
                    )
                })
            })?;
            (namespace, workgroup)
        };
        if workgroup.address.is_empty() || workgroup.port == 0 {
            return Err(configuration_error(format!(
                "Redshift Serverless workgroup '{}' has no endpoint to connect to",
                workgroup.name
            )));
        }
        connection.fill(&workgroup.address, workgroup.port, &namespace.database);
        let credentials = serverless
            .credentials(&workgroup.name, &connection.database, seconds)
            .map_err(|error| {
                request_error(error, |message| {
                    format!(
                        "GetCredentials failed for Redshift Serverless workgroup '{}': {message}",
                        workgroup.name
                    )
                })
            })?;
        Ok((workgroup.name, credentials))
    }

    fn not_found(&self, kind: &str, id: &str) -> Error {
        configuration_error(format!(
            "No Redshift Serverless {kind} found for resource '{id}' in account '{}' and region '{}'",
            self.account, self.region
        ))
    }

    /// `RequireOwnedBy`: only what the caller owns is listed, whatever account the ARN names.
    fn require_owner(&self, arn: &str, kind: &str, id: &str) -> Result<()> {
        let Self { region, account, .. } = self;
        let owner = if Arn::is_arn(arn) {
            Arn::parse(arn)?.account
        } else {
            ""
        };
        if owner == *account {
            return Ok(());
        }
        Err(configuration_error(format!(
            "Redshift Serverless {kind} '{id}' in region '{region}' belongs to account '{owner}', not to account '{account}' that the ARN names"
        )))
    }
}

#[cfg(test)]
mod tests {
    use roastedduck_ast::OnCreateConflict;
    use roastedduck_common::{CaseInsensitiveMap, OrderedMap};

    use super::*;

    #[test]
    fn an_arn_may_end_after_its_service() {
        let arn = Arn::parse("arn:aws:RDS").unwrap();
        assert_eq!(
            (arn.service.as_str(), arn.region, arn.account, arn.resource),
            ("rds", "", "", "")
        );
        let arn = Arn::parse("arn:aws:redshift:eu-west-1:1:namespace:a:b").unwrap();
        assert_eq!(
            (arn.region, arn.account, arn.resource),
            ("eu-west-1", "1", "namespace:a:b")
        );
        for wrong in ["", "arn", "arn:aws", "ARN:aws:rds", "arn::rds:::"] {
            assert!(Arn::parse(wrong).is_err(), "{wrong}");
        }
        assert!(Arn::is_arn("ARN:x") && !Arn::is_arn("ar") && !Arn::is_arn("árn:"));
    }

    #[test]
    fn a_number_ends_where_other_text_begins() {
        assert_eq!(leading_number(" 12x"), Some(12));
        assert_eq!(leading_number("-3.5"), Some(-3));
        assert_eq!(leading_number("+7"), Some(7));
        for wrong in ["", "x1", "- 1", "2147483648"] {
            assert_eq!(leading_number(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn a_connection_error_does_not_show_the_password() {
        let attach = |server| PostgresAttach {
            info: AttachInfo {
                name: ByteString::new(),
                path: ByteString::new(),
                options: OrderedMap::new(),
                on_conflict: OnCreateConflict::ErrorOnConflict,
                external_resource: None,
                parsed_options: CaseInsensitiveMap::default(),
                parsed_path: None,
            },
            server,
            password: "p'w".into(),
        };
        let redshift = attach(Server::Redshift { cluster: "c".into() });
        let error = redshift.error(Error::new(ErrorKind::Io, "no route for password='p\\'w'"));
        assert_eq!(
            error.to_string(),
            "IO Error: Unable to connect to Redshift cluster 'c': no route for password='...'"
        );
        let error = redshift.error(Error::new(ErrorKind::Io, "no route for password=redacted"));
        assert_eq!(
            error.to_string(),
            "IO Error: Unable to connect to Redshift cluster 'c': no route for password='...'"
        );
        let rds = attach(Server::Rds {
            instance: "i".into(),
            user: "u".into(),
        });
        let error = rds.error(Error::new(
            ErrorKind::Io,
            "connection to p\\'w failed: FATAL:  password authentication failed for user \"u\"",
        ));
        let text = error.to_string();
        assert!(
            text.starts_with(
                "IO Error: Unable to connect to RDS instance 'i': FATAL:  password authentication failed"
            ),
            "{text}"
        );
        assert!(
            text.contains("GRANT rds_iam TO \"u\"") && !text.contains("p\\'w"),
            "{text}"
        );
    }
}
