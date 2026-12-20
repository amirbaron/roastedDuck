//! External resources (DuckDB 2.0.1): the instance's registry of resource types
//! (`external_resource_type_registry.cpp`), its manager of registered resources
//! (`external_resources_manager.cpp`), provisioning (`launch_external_resource.cpp`) and the
//! table functions of `create_external_resource.cpp`, `external_resource_types.cpp` and
//! `external_resources.cpp`.
//!
//! A resource type is data: the names of its lifecycle callbacks (table functions or table
//! macros), resolved when they run. The callbacks run on internal connections of their own, as
//! the caller is in the middle of a query. Neither the registry nor the manager is stored or
//! transactional: the resources live outside the database, and an instance rebuilds its view of
//! them with `REGISTER EXTERNAL RESOURCE`.

use std::any::Any;
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use roastedduck_ast::{QualifiedName, QualifiedNameToStringMode};
use roastedduck_catalog::CatalogType;
use roastedduck_common::{ByteString, Error, ErrorKind, Result, byte_format};
use roastedduck_function::cast::ValueCast;
use roastedduck_function::logging::{LogLevel, LogScope};
use roastedduck_function::{
    FunctionClient, FunctionData, TableFunction, TableFunctionBindInput, TableFunctionBindOutput,
    TableFunctionReplacement, TableFunctionSet, TableScanState,
};
use roastedduck_planner::ClientContext;
use roastedduck_types::{DataChunk, LogicalType, LogicalTypeId, Value, Vector};

use crate::database::{Database, DatabaseInstance};

/// `ExternalResourceLogType::NAME`.
pub(crate) const LOG_TYPE: &str = "ExternalResource";

/// Callbacks can call external resource functions themselves: the nesting is bounded before it
/// exhausts the stack (`MAX_EXTERNAL_RESOURCE_CALLBACK_DEPTH`).
const MAX_CALLBACK_DEPTH: u64 = 16;

/// Defaults of the readiness poll (`DEFAULT_READINESS_TIMEOUT_SECONDS`,
/// `DEFAULT_POLL_INTERVAL_SECONDS`); a timeout of 0 waits indefinitely.
const DEFAULT_READINESS_TIMEOUT_SECONDS: i64 = 300;
const DEFAULT_POLL_INTERVAL_SECONDS: i64 = 5;
/// The upper bound of both (`MAX_READINESS_SECONDS`).
const MAX_READINESS_SECONDS: i64 = 30 * 24 * 60 * 60;

// ---------------------------------------------------------------------------------------------
// Registry and manager
// ---------------------------------------------------------------------------------------------

/// A kind of external resource, described by the names of its lifecycle callbacks
/// (`ExternalResourceType`). An empty optional callback is one the type opts out of.
#[derive(Clone, Debug, Default)]
pub(crate) struct ExternalResourceType {
    pub name: String,
    /// A free-form classification; `catalog` resources must report an endpoint.
    pub kind: String,
    pub create_function: String,
    pub status_function: String,
    pub destroy_function: String,
    pub resolve_function: String,
    pub list_function: String,
    /// `user` (`register_external_resource_type`) or `extension`.
    pub origin: String,
    /// The search path at registration, which the callbacks are resolved in.
    pub search_path: String,
}

/// `QualifiedName::TryParse`: the components of a dotted (and partly quoted) name, none empty.
fn try_parse_qualified_name(input: &str) -> std::result::Result<QualifiedName, String> {
    let components = QualifiedName::parse_components(input.as_bytes())?;
    if components.is_empty() || components.iter().any(|component| component.is_empty()) {
        return Err(format!(
            "Zero-length identifier in qualified name! (input: {input})"
        ));
    }
    Ok(QualifiedName::from_path(components))
}

/// `QualifiedName::Parse(name).ToString()`: a callback name with each component quoted as
/// needed, so that a name needing quotes is valid SQL and a stored string cannot inject SQL.
fn callback_sql_name(name: &str) -> Result<String> {
    let components = QualifiedName::parse_components(name.as_bytes()).map_err(Error::parser)?;
    let sql = QualifiedName::from_path(components).to_sql(QualifiedNameToStringMode::Default);
    Ok(String::from_utf8_lossy(sql.as_bytes()).into_owned())
}

/// `ValidateFunctionName`: the callbacks are resolved only when they run, so an unusable name
/// is refused here (the registry is append-only).
fn validate_function_name(ty: &ExternalResourceType, key: &str, value: &str) -> Result<()> {
    try_parse_qualified_name(value).map(|_| ()).map_err(|error| {
        Error::invalid_input(format!(
            "external resource type \"{}\": '{key}' is not a valid function name: {error}",
            ty.name
        ))
    })
}

/// `ValidateType`: the invariants of a registry entry.
fn validate_type(ty: &ExternalResourceType) -> Result<()> {
    if ty.name.is_empty() {
        return Err(Error::invalid_input("an external resource type must have a name"));
    }
    if ty.kind.is_empty() {
        return Err(Error::invalid_input(format!(
            "external resource type \"{}\": 'kind' is required",
            ty.name
        )));
    }
    if ty.create_function.is_empty() {
        return Err(Error::invalid_input(format!(
            "external resource type \"{}\": 'create_function' is required",
            ty.name
        )));
    }
    validate_function_name(ty, "create_function", &ty.create_function)?;
    for (key, value) in [
        ("status_function", &ty.status_function),
        ("destroy_function", &ty.destroy_function),
        ("resolve_function", &ty.resolve_function),
        ("list_function", &ty.list_function),
    ] {
        if !value.is_empty() {
            validate_function_name(ty, key, value)?;
        }
    }
    Ok(())
}

/// The instance's resource types (`ExternalResourceTypeRegistry`): a name is claimed by its
/// first registration, and there is no removal.
#[derive(Debug, Default)]
pub(crate) struct ExternalResourceTypeRegistry {
    types: Mutex<Vec<ExternalResourceType>>,
}

impl ExternalResourceTypeRegistry {
    /// `Add`.
    pub(crate) fn add(&self, ty: ExternalResourceType) -> Result<()> {
        validate_type(&ty)?;
        let mut types = self.types.lock().unwrap_or_else(PoisonError::into_inner);
        if types.iter().any(|existing| existing.name == ty.name) {
            return Err(Error::invalid_input(format!(
                "external resource type \"{}\" is already registered",
                ty.name
            )));
        }
        types.push(ty);
        Ok(())
    }

    /// `List`: every type, in registration order.
    pub(crate) fn list(&self) -> Vec<ExternalResourceType> {
        self.types.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// `Lookup`.
    pub(crate) fn lookup(&self, name: &str) -> Option<ExternalResourceType> {
        self.types
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|ty| ty.name == name)
            .cloned()
    }
}

/// `EXTENSION_EXTERNAL_RESOURCE_TYPES`: the types extensions are known to provide.
const EXTENSION_EXTERNAL_RESOURCE_TYPES: &[(&str, &str)] = &[
    ("aws.cloudformation.stack", "aws"),
    ("aws.s3.bucket", "aws"),
    ("aws.s3tables.bucket", "aws"),
    ("aws.system-table", "aws"),
];

/// `ProvidingExtension`: the extension known to provide the type, if any.
fn providing_extension(name: &str) -> Option<&'static str> {
    roastedduck_function::extension_entries::find_extension(name, EXTENSION_EXTERNAL_RESOURCE_TYPES)
}

/// `LookupOrAutoload`: a type not registered yet first loads the extension known to provide it
/// (`TryAutoloadFromEntry`), when known extensions may be autoloaded.
fn lookup_or_autoload(database: &Database, name: &str) -> Result<Option<ExternalResourceType>> {
    let instance = database.instance();
    if let Some(ty) = instance.external_resource_types.lookup(name) {
        return Ok(Some(ty));
    }
    let Some(extension) = providing_extension(name) else {
        return Ok(None);
    };
    if database.extension_is_loaded(extension)
        || !roastedduck_function::extension_entries::can_autoload_extension(extension)
    {
        return Ok(None);
    }
    let connection = database.connect()?;
    if connection.current_setting("autoload_known_extensions")?.as_bool() == Some(true) {
        crate::extensions::autoload_resource_provider(&connection, extension).map_err(|error| {
            Error::new_bytes(ErrorKind::Autoload, roastedduck_common::byte_format!(
                "An error occurred while trying to automatically install the required extension '{extension}:\n{}",
                error.raw_message_bytes()
            ))
        })?;
    }
    Ok(instance.external_resource_types.lookup(name))
}

/// One external resource the instance tracks, under its local name (`ExternalResource`). The
/// handle is its identity, passed back to the type's callbacks; the rest is kept for display
/// and teardown.
#[derive(Clone, Debug)]
pub(crate) struct ExternalResource {
    pub name: String,
    pub type_name: String,
    pub handle: Value,
    pub uri: String,
    pub attached_db_type: String,
    pub deleter_function: String,
    pub deleter_payload: Value,
}

/// The instance's registered resources (`ExternalResourcesManager`). Deliberately not
/// transactional: the resource exists whether or not the transaction that registered it
/// commits, and forgetting it on rollback would strand it.
#[derive(Debug, Default)]
pub(crate) struct ExternalResourcesManager {
    instances: Mutex<Vec<ExternalResource>>,
}

impl ExternalResourcesManager {
    /// `Add`.
    pub(crate) fn add(&self, resource: ExternalResource) -> Result<()> {
        if resource.name.is_empty() {
            return Err(Error::invalid_input(
                "an external resource instance must have a name",
            ));
        }
        if resource.type_name.is_empty() {
            return Err(Error::invalid_input(format!(
                "external resource \"{}\": a type is required",
                resource.name
            )));
        }
        let mut instances = self.instances.lock().unwrap_or_else(PoisonError::into_inner);
        if instances.iter().any(|existing| existing.name == resource.name) {
            return Err(Error::invalid_input(format!(
                "external resource \"{}\" is already registered",
                resource.name
            )));
        }
        instances.push(resource);
        Ok(())
    }

    /// `Remove`.
    pub(crate) fn remove(&self, name: &str) -> Option<ExternalResource> {
        let mut instances = self.instances.lock().unwrap_or_else(PoisonError::into_inner);
        let position = instances.iter().position(|resource| resource.name == name)?;
        Some(instances.remove(position))
    }

    /// `Lookup`.
    pub(crate) fn lookup(&self, name: &str) -> Option<ExternalResource> {
        self.instances
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .find(|resource| resource.name == name)
            .cloned()
    }

    /// `List`: every resource, in registration order.
    pub(crate) fn list(&self) -> Vec<ExternalResource> {
        self.instances
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }
}

// ---------------------------------------------------------------------------------------------
// Callback connections, logging and teardown
// ---------------------------------------------------------------------------------------------

/// `CreateExternalResourceCallbackConnection`: the internal connection callbacks run on, one
/// level deeper than `caller`.
pub(crate) fn callback_connection(
    database: &Database,
    caller: Option<&FunctionClient>,
) -> Result<crate::Connection> {
    if let Some(caller) = caller
        && caller.internal_depth() + 1 > MAX_CALLBACK_DEPTH
    {
        return Err(Error::invalid_input(format!(
            "External resource callbacks are nested too deeply (maximum depth {MAX_CALLBACK_DEPTH}) - does a \
             callback call itself recursively?"
        )));
    }
    database.connect_internal(caller)
}

/// The text of a failed query as `QueryResult::GetError` gives it.
fn query_error(error: &Error) -> String {
    String::from_utf8_lossy(&error.to_bytes()).into_owned()
}

/// An empty `extra_info` map (`NoExtraInfo`).
fn no_extra_info() -> Value {
    Value::map(LogicalType::VARCHAR, LogicalType::VARCHAR, Vec::new())
}

/// `ExternalResourceLogType::ConstructLogMessage`: empty identifying fields and an empty error
/// are NULL; the outcome is `ok` or `error`.
fn log_message(
    resource_type: &str,
    resource_name: &str,
    operation: &str,
    error: &str,
    extra_info: Value,
) -> ByteString {
    let nullable = |text: &str| {
        if text.is_empty() {
            Value::null(LogicalType::VARCHAR)
        } else {
            Value::varchar(text)
        }
    };
    let message = Value::struct_value(vec![
        ("resource_type".into(), nullable(resource_type)),
        ("resource_name".into(), nullable(resource_name)),
        ("operation".into(), Value::varchar(operation)),
        (
            "outcome".into(),
            Value::varchar(if error.is_empty() { "ok" } else { "error" }),
        ),
        ("error".into(), nullable(error)),
        ("extra_info".into(), extra_info),
    ]);
    message.to_varchar_bytes().unwrap_or_default()
}

/// `DUCKDB_LOG(context, ExternalResourceLogType, ...)`: one callback invocation, logged on its
/// outcome by the connection that runs the operation.
fn log_operation(
    client: &FunctionClient,
    resource_type: &str,
    resource_name: &str,
    operation: &str,
    error: &str,
    extra_info: Value,
) -> Result<()> {
    let Some(logger) = client.logger() else {
        return Ok(());
    };
    if !logger.should_log(LogScope::Connection, LOG_TYPE, LogLevel::Info) {
        return Ok(());
    }
    let message = log_message(resource_type, resource_name, operation, error, extra_info);
    logger.write_log_bytes(LogScope::Connection, LOG_TYPE, LogLevel::Info, message.as_bytes())
}

/// A deleter binding: `<deleter_function>(<deleter_payload>)` tears the resource down
/// (`ResourceDeleter`). It reaps a resource on a failed CREATE/REGISTER/ATTACH, runs DESTROY,
/// and tears down the resource an attachment owns when it is detached.
#[derive(Clone, Debug)]
pub(crate) struct ResourceDeleter {
    instance: Weak<DatabaseInstance>,
    deleter_function: String,
    deleter_payload: Value,
    resource_type: String,
    resource_name: String,
}

impl ResourceDeleter {
    pub(crate) fn new(
        database: &Database,
        deleter_function: String,
        deleter_payload: Value,
        resource_type: String,
        resource_name: String,
    ) -> Self {
        Self {
            instance: database.downgrade(),
            deleter_function,
            deleter_payload,
            resource_type,
            resource_name,
        }
    }

    /// `DeleteSQL`: `SELECT * FROM <deleter_function>(<deleter_payload>)`, or nothing without a
    /// deleter.
    fn delete_sql(&self) -> Result<Option<String>> {
        if self.deleter_function.is_empty() {
            return Ok(None);
        }
        let payload = self.deleter_payload.to_sql_string();
        Ok(Some(format!(
            "SELECT * FROM {}({})",
            callback_sql_name(&self.deleter_function)?,
            String::from_utf8_lossy(payload.as_bytes())
        )))
    }

    /// `Delete`: runs the teardown on an internal connection of its own; a failure says how to
    /// retry it, as the resource was not torn down.
    pub(crate) fn delete(&self) -> Result<()> {
        let Some(sql) = self.delete_sql()? else {
            return Ok(());
        };
        let Some(database) = Database::from_instance(&self.instance) else {
            return Err(Error::internal(
                "external resource teardown after database shutdown",
            ));
        };
        let mut connection = callback_connection(&database, None)?;
        let result = connection.query(&sql);
        let error = result.as_ref().err().map(query_error).unwrap_or_default();
        database.instance().log_manager.log_global(
            LOG_TYPE,
            LogLevel::Info,
            log_message(
                &self.resource_type,
                &self.resource_name,
                "destroy",
                &error,
                no_extra_info(),
            ),
        );
        if result.is_err() {
            return Err(Error::new(
                ErrorKind::Io,
                format!(
                    "external resource teardown failed: {error}. The resource was NOT torn down; run `{sql};` \
                     to retry the teardown"
                ),
            ));
        }
        Ok(())
    }

    /// `TryDelete`: the teardown, a failure logged as a warning.
    pub(crate) fn try_delete(&self) {
        if let Err(error) = self.delete()
            && let Some(database) = Database::from_instance(&self.instance)
        {
            database
                .instance()
                .log_manager
                .log_global("", LogLevel::Warning, error.raw_message_bytes());
        }
    }
}

/// `QualifyTableCallback`: the `catalog.schema.name` of a table function or table macro in the
/// context's search path, so that the callback resolves from any other connection later;
/// `None` if it does not resolve.
pub(crate) fn qualify_table_callback(context: &ClientContext, name: &str) -> Result<Option<String>> {
    let Ok(components) = QualifiedName::parse_components(name.as_bytes()) else {
        return Err(Error::parser(
            QualifiedName::parse_components(name.as_bytes())
                .err()
                .unwrap_or_default(),
        ));
    };
    let qualified = QualifiedName::from_path(components);
    for ty in [CatalogType::TableFunction, CatalogType::TableMacro] {
        let found = context
            .get_entry(
                qualified.catalog().clone(),
                &qualified.schema_key(),
                ty,
                qualified.name().clone(),
                true,
            )
            .ok()
            .flatten();
        if let Some(found) = found {
            let name =
                QualifiedName::from_parts(found.catalog.clone(), &found.schema, found.entry.name().clone())
                    .to_sql(QualifiedNameToStringMode::Default);
            return Ok(Some(String::from_utf8_lossy(name.as_bytes()).into_owned()));
        }
    }
    Ok(None)
}

// ---------------------------------------------------------------------------------------------
// Provisioning
// ---------------------------------------------------------------------------------------------

/// What provisioning a resource gives (`LaunchedResource`): its endpoint, the connect options
/// and the deleter binding.
#[derive(Clone, Debug)]
pub(crate) struct LaunchedResource {
    pub uri: String,
    pub attached_db_type: String,
    /// The connect options, a MAP (`uri`, `attached_db_type`, e.g. a token).
    pub result: Value,
    pub deleter_function: String,
    pub deleter_payload: Value,
}

/// `ProvisionExternalResource`: provisions a resource of type `provider` (or, with a handle,
/// resolves an existing one) through `create_external_resource` on an internal connection.
pub(crate) fn provision(
    database: &Database,
    caller: &FunctionClient,
    provider: &str,
    params: &[(ByteString, Value)],
    resource_name: &str,
    adopt_handle: &Value,
) -> Result<LaunchedResource> {
    if provider.is_empty() {
        return Err(Error::binder("EXTERNAL RESOURCE: a resource type is required"));
    }
    let mut entries = Vec::new();
    for (name, value) in params {
        if value.is_null() {
            continue;
        }
        entries.push((
            Value::try_varchar(name.as_bytes())?,
            Value::try_varchar(&value.to_varchar_bytes()?)?,
        ));
    }
    let params_map = Value::map(LogicalType::VARCHAR, LogicalType::VARCHAR, entries);
    let mut connection = callback_connection(database, Some(caller))?;
    // The name only labels the callbacks' log entries.
    let name_arg = if resource_name.is_empty() {
        String::new()
    } else {
        format!(
            ", resource_name := {}",
            sql_literal(&Value::varchar(resource_name))
        )
    };
    // A handle skips create and resolves the given one instead (REGISTER).
    let handle_arg = if adopt_handle.is_null() {
        String::new()
    } else {
        format!(", handle := {}", sql_literal(adopt_handle))
    };
    let sql = format!(
        "SELECT uri, attached_db_type, result, deleter_function, deleter_payload FROM create_external_resource({}, \
         params := {}{name_arg}{handle_arg})",
        sql_literal(&Value::varchar(provider)),
        sql_literal(&params_map)
    );
    let result = connection.query(&sql).map_err(|error| {
        Error::new(
            ErrorKind::Io,
            format!(
                "EXTERNAL RESOURCE: provisioning '{provider}' failed: {}",
                query_error(&error)
            ),
        )
    })?;
    if result.row_count() == 0 {
        return Err(Error::new(
            ErrorKind::Io,
            format!("EXTERNAL RESOURCE: create_external_resource returned no rows for '{provider}'"),
        ));
    }
    // The deleter binding first: the resource exists but nothing owns it yet, so if it turns
    // out unusable below, this is the only chance to tear it down.
    let deleter_function = result.value(3, 0);
    let mut launched = LaunchedResource {
        uri: String::new(),
        attached_db_type: String::new(),
        result: Value::null(LogicalType::map(LogicalType::VARCHAR, LogicalType::VARCHAR)),
        deleter_function: string_value(&deleter_function),
        deleter_payload: result.value(4, 0),
    };
    let uri = result.value(0, 0);
    if uri.is_null() {
        // A resource without an endpoint cannot be attached; one provisioned only to attach to
        // is reaped (never one merely borrowed through a handle).
        if adopt_handle.is_null() {
            ResourceDeleter::new(
                database,
                launched.deleter_function.clone(),
                launched.deleter_payload.clone(),
                provider.to_owned(),
                resource_name.to_owned(),
            )
            .try_delete();
        }
        return Err(Error::new(
            ErrorKind::Io,
            format!("EXTERNAL RESOURCE: provisioning '{provider}' returned a NULL uri"),
        ));
    }
    launched.uri = uri.to_varchar()?;
    let attached_db_type = result.value(1, 0);
    if !attached_db_type.is_null() {
        launched.attached_db_type = attached_db_type.to_varchar()?;
    }
    launched.result = result.value(2, 0);
    Ok(launched)
}

/// `Value::ToSQLString` as text.
fn sql_literal(value: &Value) -> String {
    String::from_utf8_lossy(value.to_sql_string().as_bytes()).into_owned()
}

/// `StringValue::Get` of a value that may be NULL (empty then).
fn string_value(value: &Value) -> String {
    if value.is_null() {
        return String::new();
    }
    value
        .as_str()
        .map_or_else(|| value.to_varchar().unwrap_or_default(), str::to_owned)
}

/// `AttachOptions::OptionSetting`: the setting an `ATTACH` option names, the access mode for
/// each of its four spellings.
fn option_setting(name: &[u8]) -> ByteString {
    let lower = name.to_ascii_lowercase();
    if matches!(
        lower.as_slice(),
        b"readonly" | b"read_only" | b"readwrite" | b"read_write"
    ) {
        return "access_mode".into();
    }
    lower.into()
}

/// `RejectOptionCollision`: a statement option for a setting the resource supplies would
/// silently overrule the resource, which dictates how it is reached.
fn reject_option_collision(info: &roastedduck_ast::AttachInfo, key: &str) -> Result<()> {
    let setting = option_setting(key.as_bytes());
    if info
        .options
        .iter()
        .any(|(name, _)| option_setting(name.as_bytes()) == setting)
    {
        return Err(Error::invalid_input(format!(
            "EXTERNAL RESOURCE: the resource supplies \"{key}\", so it cannot also be given as an option on the \
             statement"
        )));
    }
    Ok(())
}

/// `ApplyLaunchedResource`: points the attach at the provisioned endpoint, with the resource's
/// database type and its other connect options as attach options.
pub(crate) fn apply_launched_resource(
    launched: &LaunchedResource,
    info: &mut roastedduck_ast::AttachInfo,
) -> Result<()> {
    info.path = launched.uri.as_str().into();
    // An empty database type falls back to the extension prefix of the uri.
    if !launched.attached_db_type.is_empty() {
        reject_option_collision(info, "type")?;
        info.options
            .insert("type".into(), Value::varchar(&launched.attached_db_type));
    }
    if !launched.result.is_null() {
        for entry in launched.result.children().unwrap_or_default() {
            let [key, value] = entry.children().unwrap_or_default() else {
                continue;
            };
            let key = string_value(key);
            if key == "uri" || key == "attached_db_type" {
                continue;
            }
            reject_option_collision(info, &key)?;
            // No option takes NULL: consumers would read it as a value.
            if value.is_null() {
                return Err(Error::invalid_input(format!(
                    "EXTERNAL RESOURCE: NULL is not supported as a valid option for \"{key}\"; omit the key rather \
                     than returning NULL"
                )));
            }
            info.options.insert(key.as_str().into(), value.clone());
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Table functions
// ---------------------------------------------------------------------------------------------

/// The planner context a table function is bound in.
fn bind_context<'a>(input: &'a TableFunctionBindInput<'_>, function: &str) -> Result<&'a ClientContext> {
    input
        .binder
        .and_then(|binder| binder.downcast_ref::<ClientContext>())
        .ok_or_else(|| Error::internal(format!("{function} bound without a client context")))
}

/// The named parameter `name` (case-insensitive), unless NULL.
fn named<'a>(input: &'a TableFunctionBindInput<'_>, name: &str) -> Option<&'a Value> {
    input
        .named_parameters
        .iter()
        .find(|(key, _)| key.as_bytes().eq_ignore_ascii_case(name.as_bytes()))
        .map(|(_, value)| value)
        .filter(|value| !value.is_null())
}

/// Bind data that only carries a value of its own.
#[derive(Debug)]
struct Data<T: std::fmt::Debug + Send + Sync + 'static>(T);

impl<T: std::fmt::Debug + Send + Sync + 'static> FunctionData for Data<T> {
    fn as_any(&self) -> &dyn Any {
        self
    }
}

fn bind_data<'a, T: std::fmt::Debug + Send + Sync + 'static>(
    data: Option<&'a dyn FunctionData>,
    function: &str,
) -> Result<&'a T> {
    data.and_then(|data| data.as_any().downcast_ref::<Data<T>>())
        .map(|data| &data.0)
        .ok_or_else(|| Error::internal(format!("{function} without bind data")))
}

/// Writes `rows` (all of them; these functions return few) into `output` from `state.position`.
fn emit_rows(
    types: &[LogicalType],
    rows: &[Vec<Value>],
    state: &mut TableScanState,
    output: &mut DataChunk,
) -> Result<bool> {
    let start = usize::try_from(state.position)
        .unwrap_or(usize::MAX)
        .min(rows.len());
    let end = (start + roastedduck_common::STANDARD_VECTOR_SIZE).min(rows.len());
    let mut vectors: Vec<Vector> = types
        .iter()
        .map(|ty| Vector::flat(ty.clone(), (end - start).max(1)))
        .collect();
    for (position, row) in rows[start..end].iter().enumerate() {
        for (vector, value) in vectors.iter_mut().zip(row) {
            vector.set_value(position, value)?;
        }
    }
    *output = DataChunk::new(vectors, end - start);
    state.position = end as u64;
    Ok(end < rows.len())
}

/// The single `Success` row of the registry writes.
fn success_row(state: &mut TableScanState, output: &mut DataChunk) -> Result<bool> {
    emit_rows(
        &[LogicalType::BOOLEAN],
        &[vec![Value::boolean(true)]],
        state,
        output,
    )
}

fn map_type() -> LogicalType {
    LogicalType::map(LogicalType::VARCHAR, LogicalType::VARCHAR)
}

fn success_output(bind_data: Option<Arc<dyn FunctionData>>) -> TableFunctionBindOutput {
    TableFunctionBindOutput {
        return_types: vec![LogicalType::BOOLEAN],
        names: vec!["Success".into()],
        bind_data,
    }
}

/// The instance a table function runs in.
fn instance_of(context: &ClientContext) -> Result<Weak<DatabaseInstance>> {
    Ok(crate::database::instance_state(context)?.instance())
}

fn database_of(instance: &Weak<DatabaseInstance>) -> Result<Database> {
    Database::from_instance(instance)
        .ok_or_else(|| Error::internal("external resource function after database shutdown"))
}

/// `NULL` for an empty string (`OptionalString`, `NullableString`).
fn optional_string(text: &str) -> Value {
    if text.is_empty() {
        Value::null(LogicalType::VARCHAR)
    } else {
        Value::varchar(text)
    }
}

/// `register_external_resource_type(name, kind := ..., create_function := ...
/// [, status_function, destroy_function, resolve_function, list_function])`.
fn register_external_resource_type() -> TableFunctionSet {
    #[derive(Debug)]
    struct Registration {
        instance: Weak<DatabaseInstance>,
        ty: ExternalResourceType,
    }
    let mut function = TableFunction::new("register_external_resource_type", vec![LogicalType::VARCHAR])
        .with_bind(|input| {
            let context = bind_context(input, "register_external_resource_type")?;
            // `kind` and `create_function` are keyword-only parameters without a default.
            for required in ["kind", "create_function"] {
                if !input
                    .named_parameters
                    .iter()
                    .any(|(key, _)| key.as_bytes().eq_ignore_ascii_case(required.as_bytes()))
                {
                    return Err(Error::binder(format!(
                        "No function matches the given name and argument types \
                         'register_external_resource_type(...)': the keyword argument '{required}' is required.\n\
                         \tCandidate functions:\n\tregister_external_resource_type(\"name\" VARCHAR, /, *, kind VARCHAR, \
                         create_function VARCHAR, **\"options\" ANY)\n"
                    )));
                }
            }
            let name = &input.inputs[0];
            if name.is_null() || string_value(name).is_empty() {
                return Err(Error::invalid_input(
                    "register_external_resource_type: name must not be NULL or empty",
                ));
            }
            // The search path at registration, which the callbacks resolve in (as views and
            // macros record theirs).
            let search_path = context
                .function_client
                .settings()
                .and_then(|settings| settings.current_setting("search_path").ok())
                .map(|value| string_value(&value))
                .unwrap_or_default();
            let mut ty = ExternalResourceType {
                name: string_value(name),
                origin: "user".to_owned(),
                search_path,
                ..ExternalResourceType::default()
            };
            for (key, value) in input.named_parameters {
                let value = string_value(value);
                match key.to_ascii_lowercase().as_bytes() {
                    b"kind" => ty.kind = value,
                    b"create_function" => ty.create_function = value,
                    b"status_function" => ty.status_function = value,
                    b"destroy_function" => ty.destroy_function = value,
                    b"resolve_function" => ty.resolve_function = value,
                    b"list_function" => ty.list_function = value,
                    _ => {}
                }
            }
            Ok(success_output(Some(Arc::new(Data(Registration {
                instance: instance_of(context)?,
                ty,
            })))))
        })
        .with_scan(|data, _, state, output| {
            let data = bind_data::<Registration>(data, "register_external_resource_type")?;
            if state.position == 0 {
                // Append-only: a registration never removes or updates.
                database_of(&data.instance)?
                    .instance()
                    .external_resource_types
                    .add(data.ty.clone())?;
            }
            success_row(state, output)
        });
    function.named_parameters = [
        "kind",
        "create_function",
        "status_function",
        "destroy_function",
        "resolve_function",
        "list_function",
    ]
    .into_iter()
    .map(|name| (name.to_owned(), LogicalType::VARCHAR))
    .collect();
    single("register_external_resource_type", function)
}

fn single(name: &str, function: TableFunction) -> TableFunctionSet {
    let mut set = TableFunctionSet::new(name);
    set.add(function);
    set
}

/// `duckdb_external_resource_types()`.
fn duckdb_external_resource_types() -> TableFunctionSet {
    const NAMES: [&str; 8] = [
        "name",
        "kind",
        "create_function",
        "status_function",
        "destroy_function",
        "resolve_function",
        "list_function",
        "origin",
    ];
    let function = TableFunction::new("duckdb_external_resource_types", Vec::new())
        .with_bind(|input| {
            let context = bind_context(input, "duckdb_external_resource_types")?;
            Ok(TableFunctionBindOutput {
                return_types: vec![LogicalType::VARCHAR; NAMES.len()],
                names: NAMES.iter().map(|name| (*name).into()).collect(),
                bind_data: Some(Arc::new(Data(instance_of(context)?))),
            })
        })
        .with_scan(|data, _, state, output| {
            let instance = bind_data::<Weak<DatabaseInstance>>(data, "duckdb_external_resource_types")?;
            if state.local.is_none() {
                let rows: Vec<Vec<Value>> = database_of(instance)?
                    .instance()
                    .external_resource_types
                    .list()
                    .iter()
                    .map(|ty| {
                        vec![
                            Value::varchar(&ty.name),
                            Value::varchar(&ty.kind),
                            Value::varchar(&ty.create_function),
                            optional_string(&ty.status_function),
                            optional_string(&ty.destroy_function),
                            optional_string(&ty.resolve_function),
                            optional_string(&ty.list_function),
                            Value::varchar(&ty.origin),
                        ]
                    })
                    .collect();
                state.local = Some(Box::new(rows));
            }
            let rows = state
                .local
                .take()
                .and_then(|local| local.downcast::<Vec<Vec<Value>>>().ok())
                .ok_or_else(|| Error::internal("duckdb_external_resource_types lost its rows"))?;
            let more = emit_rows(&[LogicalType::VARCHAR; NAMES.len()], &rows, state, output);
            state.local = Some(rows);
            more
        });
    single("duckdb_external_resource_types", function)
}

/// The bind data of `create_external_resource`.
#[derive(Debug)]
struct CreateData {
    instance: Weak<DatabaseInstance>,
    client: Arc<FunctionClient>,
    type_name: String,
    resource_name: String,
    params: Value,
    /// A handle to adopt instead of calling `create`.
    adopt_handle: Value,
    teardown_on_failure: bool,
    timeout_seconds: i64,
    poll_interval_seconds: i64,
}

/// `RequireResourceMap`: a callback's handle or result must be a MAP, read as
/// MAP(VARCHAR, VARCHAR).
fn require_resource_map(value: &Value, function_name: &str, column: &str) -> Result<Value> {
    if value.is_null() {
        return Ok(value.clone());
    }
    if value.logical_type().id() != LogicalTypeId::Map {
        return Err(Error::invalid_input(byte_format!(
            "external resource callback \"{function_name}\" must return a MAP in its '{column}' column, got {}",
            value.logical_type()
        )));
    }
    value.default_cast_as(&map_type())
}

/// `ReadSecondsParameter`: a seconds parameter within `[minimum, MAX_READINESS_SECONDS]`.
fn read_seconds(key: &str, value: &Value, minimum: i64) -> Result<i64> {
    let seconds = value
        .default_cast_as(&LogicalType::BIGINT)?
        .as_i64()
        .unwrap_or_default();
    if !(minimum..=MAX_READINESS_SECONDS).contains(&seconds) {
        return Err(Error::invalid_input(format!(
            "create_external_resource: '{key}' must be between {minimum} and {MAX_READINESS_SECONDS}, got {seconds}"
        )));
    }
    Ok(seconds)
}

/// `MapTryGet`: the value of `key` in a MAP(VARCHAR, VARCHAR), if present.
fn map_try_get(map: &Value, key: &str) -> Option<String> {
    if map.is_null() {
        return None;
    }
    map.children().unwrap_or_default().iter().find_map(|entry| {
        let [entry_key, entry_value] = entry.children().unwrap_or_default() else {
            return None;
        };
        (!entry_key.is_null() && string_value(entry_key) == key).then(|| string_value(entry_value))
    })
}

/// The single-entry `extra_info` of a status poll (`ExtraInfo`).
fn extra_info(key: &str, value: &str) -> Value {
    Value::map(
        LogicalType::VARCHAR,
        LogicalType::VARCHAR,
        vec![(Value::varchar(key), Value::varchar(value))],
    )
}

/// Runs a callback query on the internal connection.
fn run_callback(
    connection: &mut crate::Connection,
    sql: &str,
) -> std::result::Result<crate::MaterializedResult, String> {
    connection.query(sql).map_err(|error| query_error(&error))
}

/// `CreateExternalResourceFunction`: resolves the type, calls `create` (or adopts the given
/// handle), polls `status` until the resource is ready, enforces the catalog baseline and
/// returns the endpoint with the deleter binding. A resource provisioned here is torn down
/// again if anything after `create` fails (`TeardownGuard`), unless `teardown_on_failure` is
/// off.
fn create_external_resource_row(data: &CreateData) -> Result<Vec<Value>> {
    let database = database_of(&data.instance)?;
    let client = &*data.client;
    let ty = lookup_or_autoload(&database, &data.type_name)?;
    let Some(ty) = ty else {
        if let Some(extension) = providing_extension(&data.type_name) {
            return Err(Error::invalid_input(format!(
                "create_external_resource: unknown resource type \"{}\": it is provided by the {extension} extension, \
                 which could not be autoloaded. Try: INSTALL {extension}; LOAD {extension};",
                data.type_name
            )));
        }
        return Err(Error::invalid_input(format!(
            "create_external_resource: unknown resource type \"{}\"",
            data.type_name
        )));
    };
    let mut connection = callback_connection(&database, Some(client))?;
    // The callbacks resolve in the search path captured at registration.
    if !ty.search_path.is_empty() {
        let sql = format!(
            "SET search_path = {}",
            sql_literal(&Value::varchar(&ty.search_path))
        );
        if let Err(error) = run_callback(&mut connection, &sql) {
            return Err(Error::invalid_input(format!(
                "create_external_resource: could not apply resource type \"{}\" registered search path ({}): {error}",
                data.type_name, ty.search_path
            )));
        }
    }
    let adopting = !data.adopt_handle.is_null();
    let handle = if adopting {
        require_resource_map(&data.adopt_handle, &data.type_name, "handle")?
    } else {
        if ty.create_function.is_empty() {
            return Err(Error::invalid_input(format!(
                "create_external_resource: resource type \"{}\" has no create function",
                data.type_name
            )));
        }
        // The operation's outcome is logged, not the callback query's: a result that breaks the
        // contract is a failed create.
        let created = (|| {
            let sql = format!(
                "SELECT * FROM {}({})",
                callback_sql_name(&ty.create_function)?,
                sql_literal(&data.params)
            );
            let result = run_callback(&mut connection, &sql).map_err(|error| {
                Error::new(
                    ErrorKind::Io,
                    format!(
                        "create_external_resource: create function \"{}\" failed: {error}",
                        ty.create_function
                    ),
                )
            })?;
            if result.row_count() == 0 {
                return Err(Error::invalid_input(format!(
                    "create_external_resource: create function \"{}\" returned no rows",
                    ty.create_function
                )));
            }
            let handle = require_resource_map(&result.value(0, 0), &ty.create_function, "handle")?;
            if handle.is_null() {
                // Without a handle the resource could never be torn down.
                return Err(Error::invalid_input(format!(
                    "create_external_resource: create function \"{}\" returned a NULL handle",
                    ty.create_function
                )));
            }
            Ok(handle)
        })();
        let error = created
            .as_ref()
            .err()
            .map(|error| error.raw_message().into_owned())
            .unwrap_or_default();
        log_operation(
            client,
            &data.type_name,
            &data.resource_name,
            "create",
            &error,
            no_extra_info(),
        )?;
        created?
    };
    // From here the resource is ours to tear down on failure, if we provisioned it.
    let teardown = !adopting && data.teardown_on_failure;
    let ready = await_ready(data, &ty, &mut connection, &handle);
    let ready =
        ready.and_then(|status_result| finish_create(data, &ty, &mut connection, &handle, status_result));
    if ready.is_err() && teardown && !ty.destroy_function.is_empty() {
        // Best-effort: the original failure is reported, the teardown's is only logged.
        let outcome = callback_sql_name(&ty.destroy_function).map(|name| {
            let sql = format!("SELECT * FROM {name}({})", sql_literal(&handle));
            run_callback(&mut connection, &sql).err().unwrap_or_default()
        });
        let error = match outcome {
            Ok(error) => error,
            Err(error) => error.raw_message().into_owned(),
        };
        let _ = log_operation(
            client,
            &data.type_name,
            &data.resource_name,
            "destroy",
            &error,
            no_extra_info(),
        );
    }
    ready
}

/// The readiness poll: `status(handle)` until its state is `ready` or `failed`, interruptible
/// and bounded by `timeout_seconds` (0: no bound). Every poll is logged once its outcome is known.
fn await_ready(
    data: &CreateData,
    ty: &ExternalResourceType,
    connection: &mut crate::Connection,
    handle: &Value,
) -> Result<Value> {
    let client = &*data.client;
    if ty.status_function.is_empty() {
        return Err(Error::invalid_input(format!(
            "create_external_resource: resource type \"{}\" has no status function (required to await readiness)",
            data.type_name
        )));
    }
    let deadline = (data.timeout_seconds > 0)
        .then(|| Instant::now().checked_add(Duration::from_secs(data.timeout_seconds as u64)))
        .flatten();
    loop {
        // The loop never yields to the executor, so it checks for Ctrl-C and
        // `max_execution_time` itself.
        client.interrupt_check()?;
        let mut status_state = String::new();
        let poll = (|| {
            let sql = format!(
                "SELECT state, result FROM {}({})",
                callback_sql_name(&ty.status_function)?,
                sql_literal(handle)
            );
            let result = run_callback(connection, &sql).map_err(|error| {
                Error::new(
                    ErrorKind::Io,
                    format!(
                        "create_external_resource: status function \"{}\" failed: {error}",
                        ty.status_function
                    ),
                )
            })?;
            if result.row_count() == 0 {
                return Err(Error::invalid_input(format!(
                    "create_external_resource: status function \"{}\" returned no rows",
                    ty.status_function
                )));
            }
            let state = result.value(0, 0);
            status_state = if state.is_null() {
                String::new()
            } else {
                state.to_varchar()?
            };
            if status_state == "failed" {
                return Err(Error::new(
                    ErrorKind::Io,
                    format!(
                        "create_external_resource: resource \"{}\" reported state 'failed'",
                        data.type_name
                    ),
                ));
            }
            if status_state == "ready" {
                return require_resource_map(&result.value(1, 0), &ty.status_function, "result").map(Some);
            }
            if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                return Err(Error::new(
                    ErrorKind::Io,
                    format!(
                        "create_external_resource: timed out awaiting readiness for \"{}\" (last state '{status_state}')",
                        data.type_name
                    ),
                ));
            }
            Ok(None)
        })();
        match &poll {
            Ok(_) => {
                let info = if status_state.is_empty() {
                    no_extra_info()
                } else {
                    extra_info("state", &status_state)
                };
                log_operation(client, &data.type_name, &data.resource_name, "status", "", info)?;
            }
            Err(error) => {
                log_operation(
                    client,
                    &data.type_name,
                    &data.resource_name,
                    "status",
                    &error.raw_message(),
                    no_extra_info(),
                )?;
            }
        }
        if let Some(status_result) = poll? {
            return Ok(status_result);
        }
        // An interruptible wait: the poll interval in short slices.
        let poll_until = Instant::now() + Duration::from_secs(data.poll_interval_seconds as u64);
        while Instant::now() < poll_until {
            client.interrupt_check()?;
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

/// The catalog baseline and the deleter binding of a ready resource: the output row.
fn finish_create(
    data: &CreateData,
    ty: &ExternalResourceType,
    connection: &mut crate::Connection,
    handle: &Value,
    status_result: Value,
) -> Result<Vec<Value>> {
    // A catalog resource must expose `uri` and `attached_db_type`.
    let uri = map_try_get(&status_result, "uri");
    let attached_db_type = map_try_get(&status_result, "attached_db_type");
    if ty.kind == "catalog" {
        if uri.as_deref().is_none_or(str::is_empty) {
            return Err(Error::invalid_input(format!(
                "create_external_resource: catalog resource \"{}\" is missing 'uri' in its status result",
                data.type_name
            )));
        }
        if attached_db_type.as_deref().is_none_or(str::is_empty) {
            return Err(Error::invalid_input(format!(
                "create_external_resource: catalog resource \"{}\" is missing 'attached_db_type' in its status result",
                data.type_name
            )));
        }
    }
    // Callbacks in a non-default search path hand back the destroy function fully qualified,
    // so that the deleter binding resolves from any other connection later.
    let mut deleter_function = ty.destroy_function.clone();
    if !deleter_function.is_empty() && !ty.search_path.is_empty() {
        let qualified = connection.qualify_table_callback(&deleter_function)?;
        if let Some(qualified) = qualified {
            deleter_function = qualified;
        }
    }
    Ok(vec![
        handle.clone(),
        uri.map_or_else(|| Value::null(LogicalType::VARCHAR), Value::varchar),
        attached_db_type.map_or_else(|| Value::null(LogicalType::VARCHAR), Value::varchar),
        status_result,
        optional_string(&deleter_function),
        handle.clone(),
    ])
}

/// `create_external_resource(type [, params, resource_name, handle, teardown_on_failure,
/// timeout_seconds, poll_interval_seconds])`.
fn create_external_resource() -> TableFunctionSet {
    let types = || {
        vec![
            map_type(),
            LogicalType::VARCHAR,
            LogicalType::VARCHAR,
            map_type(),
            LogicalType::VARCHAR,
            map_type(),
        ]
    };
    let mut function = TableFunction::new("create_external_resource", vec![LogicalType::VARCHAR])
        .with_bind(move |input| {
            let context = bind_context(input, "create_external_resource")?;
            if input.inputs[0].is_null() {
                return Err(Error::invalid_input(
                    "create_external_resource: the type name must not be NULL",
                ));
            }
            let mut data = CreateData {
                instance: instance_of(context)?,
                client: Arc::clone(&context.function_client),
                type_name: string_value(&input.inputs[0]),
                resource_name: String::new(),
                params: Value::map(LogicalType::VARCHAR, LogicalType::VARCHAR, Vec::new()),
                adopt_handle: Value::null(map_type()),
                teardown_on_failure: true,
                timeout_seconds: DEFAULT_READINESS_TIMEOUT_SECONDS,
                poll_interval_seconds: DEFAULT_POLL_INTERVAL_SECONDS,
            };
            for (key, value) in input.named_parameters {
                if value.is_null() {
                    continue;
                }
                match key.to_ascii_lowercase().as_bytes() {
                    b"params" => data.params = value.clone(),
                    b"resource_name" => data.resource_name = string_value(value),
                    // Any handle convertible to a MAP: a STRUCT of the handle's fields too.
                    b"handle" => {
                        data.adopt_handle = if value.logical_type().id() == LogicalTypeId::Map {
                            value.clone()
                        } else {
                            value.default_cast_as(&map_type())?
                        };
                    }
                    b"teardown_on_failure" => data.teardown_on_failure = value.as_bool().unwrap_or(true),
                    b"timeout_seconds" => data.timeout_seconds = read_seconds("timeout_seconds", value, 0)?,
                    b"poll_interval_seconds" => {
                        data.poll_interval_seconds = read_seconds("poll_interval_seconds", value, 1)?;
                    }
                    _ => {}
                }
            }
            Ok(TableFunctionBindOutput {
                return_types: types(),
                names: [
                    "handle",
                    "uri",
                    "attached_db_type",
                    "result",
                    "deleter_function",
                    "deleter_payload",
                ]
                .map(Into::into)
                .to_vec(),
                bind_data: Some(Arc::new(Data(data))),
            })
        })
        .with_scan(move |data, _, state, output| {
            let data = bind_data::<CreateData>(data, "create_external_resource")?;
            if state.position != 0 {
                *output = DataChunk::new(types().into_iter().map(|ty| Vector::flat(ty, 1)).collect(), 0);
                return Ok(false);
            }
            let row = create_external_resource_row(data)?;
            emit_rows(&types(), &[row], state, output)
        });
    function.named_parameters = vec![
        ("params".to_owned(), map_type()),
        ("resource_name".to_owned(), LogicalType::VARCHAR),
        ("handle".to_owned(), LogicalType::ANY),
        ("teardown_on_failure".to_owned(), LogicalType::BOOLEAN),
        ("timeout_seconds".to_owned(), LogicalType::BIGINT),
        ("poll_interval_seconds".to_owned(), LogicalType::BIGINT),
    ];
    single("create_external_resource", function)
}

/// The bind data of `destroy_external_resource`.
#[derive(Debug)]
struct DestroyData {
    instance: Weak<DatabaseInstance>,
    client: Arc<FunctionClient>,
    deleter_function: String,
    deleter_payload: Value,
}

/// `destroy_external_resource(deleter_function, payload)`: invokes a deleter binding.
fn destroy_external_resource() -> TableFunctionSet {
    let function = TableFunction::new(
        "destroy_external_resource",
        vec![LogicalType::VARCHAR, LogicalType::ANY],
    )
    .with_bind(|input| {
        let context = bind_context(input, "destroy_external_resource")?;
        if input.inputs[0].is_null() || string_value(&input.inputs[0]).is_empty() {
            return Err(Error::invalid_input(
                "destroy_external_resource: the deleter function must not be NULL or empty",
            ));
        }
        Ok(success_output(Some(Arc::new(Data(DestroyData {
            instance: instance_of(context)?,
            client: Arc::clone(&context.function_client),
            deleter_function: string_value(&input.inputs[0]),
            deleter_payload: input.inputs[1].clone(),
        })))))
    })
    .with_scan(|data, _, state, output| {
        let data = bind_data::<DestroyData>(data, "destroy_external_resource")?;
        if state.position == 0 {
            let database = database_of(&data.instance)?;
            let mut connection = callback_connection(&database, Some(&data.client))?;
            // The deleter binding does not say which resource it tears down.
            let destroyed = (|| {
                let sql = format!(
                    "SELECT * FROM {}({})",
                    callback_sql_name(&data.deleter_function)?,
                    sql_literal(&data.deleter_payload)
                );
                run_callback(&mut connection, &sql).map(|_| ()).map_err(|error| {
                    Error::new(
                        ErrorKind::Io,
                        format!(
                            "destroy_external_resource: deleter function \"{}\" failed: {error}",
                            data.deleter_function
                        ),
                    )
                })
            })();
            let error = destroyed
                .as_ref()
                .err()
                .map(|error| error.raw_message().into_owned())
                .unwrap_or_default();
            log_operation(&data.client, "", "", "destroy", &error, no_extra_info())?;
            destroyed?;
        }
        success_row(state, output)
    });
    single("destroy_external_resource", function)
}

/// The column names of `duckdb_external_resources()`.
const RESOURCE_COLUMNS: [&str; 8] = [
    "name",
    "type",
    "managed",
    "state",
    "reference",
    "uri",
    "attached_db_type",
    "handle",
];

fn resource_types() -> Vec<LogicalType> {
    vec![
        LogicalType::VARCHAR,
        LogicalType::VARCHAR,
        LogicalType::BOOLEAN,
        LogicalType::VARCHAR,
        LogicalType::VARCHAR,
        LogicalType::VARCHAR,
        LogicalType::VARCHAR,
        map_type(),
    ]
}

/// `ReadParameters` of `duckdb_external_resources`: `discover` and the type to list (empty:
/// every type).
fn read_resource_parameters(input: &TableFunctionBindInput<'_>) -> (bool, String) {
    let discover = named(input, "discover").and_then(Value::as_bool).unwrap_or(false);
    let ty = named(input, "type").map(string_value).unwrap_or_default();
    (discover, ty)
}

/// `RegistryScan`: the registry listing restricted to `ty`, as SQL.
fn registry_scan(ty: &str) -> String {
    if ty.is_empty() {
        return "duckdb_external_resources()".to_owned();
    }
    format!(
        "duckdb_external_resources(type := {})",
        sql_literal(&Value::varchar(ty))
    )
}

/// `ExternalResourcesBindReplace`: with `discover`, the registry UNION ALL one branch per type
/// with a list callback, each anti-joined against the registry by handle, so a resource
/// registered here shows once, as managed.
fn resources_bind_replace(input: &TableFunctionBindInput<'_>) -> Result<Option<TableFunctionReplacement>> {
    let (discover, restricted) = read_resource_parameters(input);
    if !discover {
        return Ok(None);
    }
    let context = bind_context(input, "duckdb_external_resources")?;
    let database = database_of(&instance_of(context)?)?;
    let instance = database.instance();
    let mut branches = vec![format!(
        "SELECT name, type, managed, NULL::VARCHAR AS state, NULL::VARCHAR AS reference, uri, attached_db_type, \
         handle FROM {}",
        registry_scan(&restricted)
    )];
    let mut matched = false;
    for ty in instance.external_resource_types.list() {
        if !restricted.is_empty() && restricted != ty.name {
            continue;
        }
        matched = true;
        if ty.list_function.is_empty() {
            // A type without a list callback has nothing to discover.
            continue;
        }
        // Resolved in the caller's search path, so the SQL does not depend on it.
        let Some(callback) = qualify_table_callback(context, &ty.list_function)? else {
            return Err(Error::invalid_input(format!(
                "external resource discovery for type \"{}\": the list callback \"{}\" does not exist",
                ty.name, ty.list_function
            )));
        };
        // The callback's rows carry its name, so a binder error about a missing column names it.
        let type_literal = sql_literal(&Value::varchar(&ty.name));
        let alias = roastedduck_ast::keyword::write_quoted(&ty.list_function, '"');
        branches.push(format!(
            "SELECT {alias}.name::VARCHAR AS name, {type_literal} AS type, false AS managed, {alias}.state::VARCHAR AS \
             state, {alias}.reference::VARCHAR AS reference, NULL::VARCHAR AS uri, NULL::VARCHAR AS attached_db_type, \
             {alias}.handle::MAP(VARCHAR, VARCHAR) AS handle FROM {callback}(MAP {{}}::MAP(VARCHAR, VARCHAR)) AS \
             {alias} ANTI JOIN {} AS registry ON {alias}.handle = registry.handle",
            registry_scan(&ty.name)
        ));
    }
    // A type no provider and no registration knows is most likely a typo.
    if !matched
        && !restricted.is_empty()
        && !instance
            .external_resources
            .list()
            .iter()
            .any(|resource| resource.type_name == restricted)
    {
        return Err(Error::invalid_input(format!(
            "duckdb_external_resources: unknown resource type \"{restricted}\""
        )));
    }
    Ok(Some(TableFunctionReplacement {
        query: branches.join(" UNION ALL "),
        error: String::new(),
    }))
}

/// `duckdb_external_resources(discover := false, type := NULL)`: the registered resources;
/// with `discover`, also what the types' list callbacks report.
fn duckdb_external_resources() -> TableFunctionSet {
    #[derive(Debug)]
    struct Listing {
        instance: Weak<DatabaseInstance>,
        ty: String,
    }
    let mut function = TableFunction::new("duckdb_external_resources", Vec::new())
        .with_bind(|input| {
            let context = bind_context(input, "duckdb_external_resources")?;
            Ok(TableFunctionBindOutput {
                return_types: resource_types(),
                names: RESOURCE_COLUMNS.iter().map(|name| (*name).into()).collect(),
                bind_data: Some(Arc::new(Data(Listing {
                    instance: instance_of(context)?,
                    ty: read_resource_parameters(input).1,
                }))),
            })
        })
        .with_scan(|data, _, state, output| {
            let listing = bind_data::<Listing>(data, "duckdb_external_resources")?;
            if state.local.is_none() {
                let rows: Vec<Vec<Value>> = database_of(&listing.instance)?
                    .instance()
                    .external_resources
                    .list()
                    .into_iter()
                    .filter(|resource| listing.ty.is_empty() || listing.ty == resource.type_name)
                    .map(|resource| {
                        vec![
                            Value::varchar(&resource.name),
                            Value::varchar(&resource.type_name),
                            Value::boolean(true),
                            Value::null(LogicalType::VARCHAR),
                            Value::null(LogicalType::VARCHAR),
                            optional_string(&resource.uri),
                            optional_string(&resource.attached_db_type),
                            if resource.handle.is_null() {
                                Value::null(map_type())
                            } else {
                                resource.handle
                            },
                        ]
                    })
                    .collect();
                state.local = Some(Box::new(rows));
            }
            let rows = state
                .local
                .take()
                .and_then(|local| local.downcast::<Vec<Vec<Value>>>().ok())
                .ok_or_else(|| Error::internal("duckdb_external_resources lost its rows"))?;
            let more = emit_rows(&resource_types(), &rows, state, output);
            state.local = Some(rows);
            more
        });
    function.bind_replace = Some(Arc::new(resources_bind_replace));
    function.named_parameters = vec![
        ("discover".to_owned(), LogicalType::BOOLEAN),
        ("type".to_owned(), LogicalType::VARCHAR),
    ];
    single("duckdb_external_resources", function)
}

/// `register_external_resource(type, name, handle [, uri, attached_db_type,
/// deleter_function])`: records an already provisioned resource; provisions nothing.
fn register_external_resource() -> TableFunctionSet {
    #[derive(Debug)]
    struct Registration {
        instance: Weak<DatabaseInstance>,
        resource: ExternalResource,
    }
    let mut function = TableFunction::new(
        "register_external_resource",
        vec![LogicalType::VARCHAR, LogicalType::VARCHAR, map_type()],
    )
    .with_bind(|input| {
        let context = bind_context(input, "register_external_resource")?;
        if input.inputs[0].is_null() || input.inputs[1].is_null() {
            return Err(Error::invalid_input(
                "register_external_resource: the type and name must not be NULL",
            ));
        }
        if input.inputs[2].is_null() {
            return Err(Error::invalid_input(
                "register_external_resource: the handle must not be NULL",
            ));
        }
        // The handle is the durable identity and doubles as the deleter payload.
        let mut resource = ExternalResource {
            name: string_value(&input.inputs[1]),
            type_name: string_value(&input.inputs[0]),
            handle: input.inputs[2].clone(),
            uri: String::new(),
            attached_db_type: String::new(),
            deleter_function: String::new(),
            deleter_payload: input.inputs[2].clone(),
        };
        for (key, value) in input.named_parameters {
            if value.is_null() {
                continue;
            }
            match key.to_ascii_lowercase().as_bytes() {
                b"uri" => resource.uri = string_value(value),
                b"attached_db_type" => resource.attached_db_type = string_value(value),
                b"deleter_function" => {
                    // Qualified in the registering connection's search path, as teardown runs on
                    // an internal connection; as given when it does not resolve (yet).
                    let deleter = string_value(value);
                    resource.deleter_function = qualify_table_callback(context, &deleter)?.unwrap_or(deleter);
                }
                _ => {}
            }
        }
        Ok(success_output(Some(Arc::new(Data(Registration {
            instance: instance_of(context)?,
            resource,
        })))))
    })
    .with_scan(|data, _, state, output| {
        let data = bind_data::<Registration>(data, "register_external_resource")?;
        if state.position == 0 {
            database_of(&data.instance)?
                .instance()
                .external_resources
                .add(data.resource.clone())?;
        }
        success_row(state, output)
    });
    function.named_parameters = ["uri", "attached_db_type", "deleter_function"]
        .into_iter()
        .map(|name| (name.to_owned(), LogicalType::VARCHAR))
        .collect();
    single("register_external_resource", function)
}

/// `deregister_external_resource(name)`: forgets a registered resource without tearing it
/// down.
fn deregister_external_resource() -> TableFunctionSet {
    #[derive(Debug)]
    struct Deregistration {
        instance: Weak<DatabaseInstance>,
        name: String,
    }
    let function = TableFunction::new("deregister_external_resource", vec![LogicalType::VARCHAR])
        .with_bind(|input| {
            let context = bind_context(input, "deregister_external_resource")?;
            if input.inputs[0].is_null() || string_value(&input.inputs[0]).is_empty() {
                return Err(Error::invalid_input(
                    "deregister_external_resource: the name must not be NULL or empty",
                ));
            }
            Ok(success_output(Some(Arc::new(Data(Deregistration {
                instance: instance_of(context)?,
                name: string_value(&input.inputs[0]),
            })))))
        })
        .with_scan(|data, _, state, output| {
            let data = bind_data::<Deregistration>(data, "deregister_external_resource")?;
            if state.position == 0
                && database_of(&data.instance)?
                    .instance()
                    .external_resources
                    .remove(&data.name)
                    .is_none()
            {
                return Err(Error::invalid_input(format!(
                    "deregister_external_resource: \"{}\" is not registered",
                    data.name
                )));
            }
            success_row(state, output)
        });
    single("deregister_external_resource", function)
}

/// The external resource table functions, in the order DuckDB registers them.
pub(crate) fn table_functions() -> Vec<TableFunctionSet> {
    vec![
        register_external_resource_type(),
        duckdb_external_resource_types(),
        create_external_resource(),
        destroy_external_resource(),
        duckdb_external_resources(),
        register_external_resource(),
        deregister_external_resource(),
    ]
}

// ---------------------------------------------------------------------------------------------
// CREATE / REGISTER / DESTROY EXTERNAL RESOURCE
// ---------------------------------------------------------------------------------------------

/// `RegisterExternalResource` of `PhysicalExternalResource`: provisions the resource (CREATE)
/// or takes over an existing handle (REGISTER), then records it under its name.
pub(crate) fn register_statement(
    database: &Database,
    caller: &FunctionClient,
    data: &roastedduck_planner::operator::BoundExternalResource,
) -> Result<()> {
    let manager = &database.instance().external_resources;
    let name = String::from_utf8_lossy(data.name.as_bytes()).into_owned();
    // A clash is refused before provisioning, so that it does not spin up (and tear down) a
    // resource needlessly; `add` checks again for a concurrent registration.
    if manager.lookup(&name).is_some() {
        return Err(Error::invalid_input(format!(
            "external resource \"{name}\" is already registered"
        )));
    }
    let params: Vec<(ByteString, Value)> = data
        .params
        .iter()
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    let launched = provision(database, caller, &data.type_name, &params, &name, &data.handle)?;
    let resource = ExternalResource {
        name: name.clone(),
        type_name: data.type_name.clone(),
        handle: launched.deleter_payload.clone(),
        uri: launched.uri.clone(),
        attached_db_type: launched.attached_db_type.clone(),
        deleter_function: launched.deleter_function.clone(),
        deleter_payload: launched.deleter_payload.clone(),
    };
    if let Err(error) = manager.add(resource) {
        // Provisioned, but nothing owns it: torn down best-effort, the registration error wins.
        ResourceDeleter::new(
            database,
            launched.deleter_function,
            launched.deleter_payload,
            data.type_name.clone(),
            name,
        )
        .try_delete();
        return Err(error);
    }
    Ok(())
}

/// `DestroyExternalResource` up to the borrowers: tears the resource down, then forgets it.
/// Teardown first: after a failed teardown the resource stays registered, so that DESTROY can
/// be retried. Returns the resource's name, whose borrowing attachments the caller detaches.
pub(crate) fn destroy_statement(database: &Database, name: &[u8]) -> Result<String> {
    let manager = &database.instance().external_resources;
    let name = String::from_utf8_lossy(name).into_owned();
    let Some(resource) = manager.lookup(&name) else {
        return Err(Error::invalid_input(format!(
            "external resource \"{name}\" is not registered"
        )));
    };
    // Never blocked by a borrower: DESTROY is what stops the meter.
    ResourceDeleter::new(
        database,
        resource.deleter_function,
        resource.deleter_payload,
        resource.type_name,
        resource.name.clone(),
    )
    .delete()?;
    manager.remove(&name);
    Ok(resource.name)
}
