//! The kinds of external resources: buckets, table buckets, stacks and system tables. The
//! functions here are what DuckDB calls to create, find and destroy one. Each is SQL over the
//! functions that anyone can call.

use roastedduck_common::profiling::current_timestamp;
use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_function::cast::ValueCast;
use roastedduck_function::{FunctionState, ScalarFunction, ScalarFunctionSet, TableFunctionSet};
use roastedduck_types::{DataChunk, LogicalType, Timestamp, Value, Vector};

use super::arguments::{map, map_type, null_text, nullable_entries, unique_map};
use super::sql::{self, literal, secret_argument};
use crate::action_function::{Action, Rows, action_function};
use crate::external_resources::{ExternalResourceType, sql_literal};

const VARCHAR: LogicalType = LogicalType::VARCHAR;

const BUCKET: &str = "aws.s3.bucket";
const TABLE_BUCKET: &str = "aws.s3tables.bucket";
const STACK: &str = "aws.cloudformation.stack";
const SYSTEM_TABLE: &str = "aws.system-table";

/// The tag with the kind of a resource, by which it is still known when this process is gone.
const TYPE_TAG: &str = "duckdb-external-resource-type";

/// The parameters or the handle that a function is called with.
struct Input(Value);

impl Input {
    fn entries(&self) -> Result<Vec<(String, Option<String>)>> {
        nullable_entries(&self.0)
    }

    /// Empty if it is absent or NULL.
    fn get(&self, key: &str) -> Result<String> {
        let entry = self.entries()?.into_iter().find(|(name, _)| name == key);
        Ok(entry.and_then(|(_, value)| value).unwrap_or_default())
    }
}

type Columns = Vec<(&'static str, LogicalType)>;

fn callback(
    name: &'static str,
    argument: LogicalType,
    columns: fn() -> Columns,
    run: fn(&Input) -> Result<Rows>,
) -> TableFunctionSet {
    super::single(action_function(name, vec![argument], columns, move |input| {
        let input = Input(input.inputs[0].clone());
        Ok(Action(Box::new(move || run(&input))))
    }))
}

fn handle_column() -> Columns {
    vec![("handle", map_type())]
}

fn status_columns() -> Columns {
    vec![("state", VARCHAR), ("result", map_type())]
}

fn destroy_columns() -> Columns {
    vec![("status", VARCHAR)]
}

fn resolve_columns() -> Columns {
    vec![
        ("handle", map_type()),
        ("name", VARCHAR),
        ("reference", VARCHAR),
        ("state", VARCHAR),
    ]
}

fn list_columns() -> Columns {
    let mut columns = resolve_columns();
    columns.push(("metadata", map_type()));
    columns
}

fn invalid(message: impl Into<String>) -> Error {
    Error::invalid_input(message.into())
}

/// The only value that `rows` are about.
fn single_row(task: &str, mut rows: Rows) -> Result<Rows> {
    if rows.is_empty() {
        return Err(Error::new(ErrorKind::Io, format!("{task} failed: no rows")));
    }
    rows.truncate(1);
    Ok(rows)
}

fn default_name(name: String) -> Result<String> {
    if name.is_empty() {
        return Ok(format!("duckdb-{}", super::random_digits()?));
    }
    Ok(name)
}

fn type_tag(resource: &str) -> String {
    sql_literal(&map([(TYPE_TAG, resource)]))
}

// Buckets

fn create_bucket(parameters: &Input) -> Result<Rows> {
    let name = default_name(parameters.get("name")?)?;
    let region = parameters.get("region")?;
    let region = if region.is_empty() {
        String::new()
    } else {
        format!(", region := {}", literal(&region))
    };
    let query = format!(
        "SELECT handle FROM s3_create_bucket({}{region}, tags := {})",
        literal(&name),
        type_tag(BUCKET)
    );
    single_row("s3 create", sql::run("s3 create", &query)?)
}

/// The handle with only what the functions on buckets read.
fn bucket_handle(handle: &Input, task: &str) -> Result<String> {
    let name = handle.get("name")?;
    if name.is_empty() {
        return Err(invalid(format!("{task}: handle is missing 'name'")));
    }
    let region = handle.get("region")?;
    let region = if region.is_empty() {
        null_text()
    } else {
        Value::varchar(region)
    };
    let entries = vec![
        (Value::varchar("name"), Value::varchar(name)),
        (Value::varchar("region"), region),
    ];
    Ok(sql_literal(&Value::map(VARCHAR, VARCHAR, entries)))
}

/// A bucket has nothing to wait for: it is ready if it exists.
fn bucket_status(handle: &Input) -> Result<Rows> {
    let handle = bucket_handle(handle, "s3 status")?;
    let query = format!(
        "SELECT 'ready' AS state, MAP {{'uri': 's3://' || name || '/', 'arn': arn, 'region': region}} AS result FROM s3_get_bucket({handle})"
    );
    single_row("s3 status", sql::run("s3 status", &query)?)
}

/// Only deletes an empty bucket: whoever destroys a resource did not ask to delete its objects.
fn destroy_bucket(handle: &Input) -> Result<Rows> {
    let handle = bucket_handle(handle, "s3 destroy")?;
    let query = format!("SELECT status FROM s3_delete_bucket({handle}, cascade := false)");
    single_row("s3 destroy", sql::run("s3 destroy", &query)?)
}

fn list_buckets(parameters: &Input) -> Result<Rows> {
    let region = parameters.get("region")?;
    let region = if region.is_empty() {
        String::new()
    } else {
        format!("region := {}", literal(&region))
    };
    sql::run(
        "s3 list",
        &format!(
            "SELECT MAP {{'name': name, 'region': region}} AS handle, name, 's3://' || name || '/' AS reference, 'ready' AS state, MAP {{'region': region, 'created_at': created_at::VARCHAR}} AS metadata FROM s3_buckets({region})"
        ),
    )
}

// Table buckets

/// The handle also has the namespace that becomes the default schema of the attached catalog.
fn create_table_bucket(parameters: &Input) -> Result<Rows> {
    let name = default_name(parameters.get("name")?)?;
    let region = parameters.get("region")?;
    let region = if region.is_empty() {
        String::new()
    } else {
        format!(", region := {}", literal(&region))
    };
    let namespace = parameters
        .entries()?
        .into_iter()
        .rfind(|(key, _)| key.eq_ignore_ascii_case("namespace"))
        .map_or_else(|| "default".to_owned(), |(_, value)| value.unwrap_or_default());
    let query = format!(
        "SELECT handle FROM s3tables_create_table_bucket({}{region}, tags := {})",
        literal(&name),
        type_tag(TABLE_BUCKET)
    );
    let handle = sql::first_value(sql::run("s3tables create", &query)?);
    let arn = handle.map_or_else(|| Ok(String::new()), |handle| Input(handle).get("arn"))?;
    if arn.is_empty() {
        return Err(Error::new(
            ErrorKind::Io,
            format!(
                "s3tables create: s3tables_create_table_bucket returned an empty ARN for '{name}'. If an AWS create request was sent, the bucket may already exist; list it with s3tables_table_buckets() and adopt it with REGISTER EXTERNAL RESOURCE"
            ),
        ));
    }
    let mut handle = vec![("arn", arn)];
    if !namespace.is_empty() {
        handle.push(("namespace", namespace));
    }
    Ok(vec![vec![map(handle)]])
}

fn table_bucket_arn(handle: &Input, task: &str) -> Result<String> {
    let arn = handle.get("arn")?;
    if arn.is_empty() {
        return Err(invalid(format!("{task}: handle is missing 'arn'")));
    }
    Ok(arn)
}

/// The result says how to attach the bucket. Its names are in lower case, as names in SQL have
/// no case, and a new bucket has no namespace yet to put a table in.
fn table_bucket_status(handle: &Input) -> Result<Rows> {
    let arn = table_bucket_arn(handle, "s3tables status")?;
    let namespace = handle.get("namespace")?;
    let schema = if namespace.is_empty() {
        String::new()
    } else {
        format!(
            ", 'default_schema': {}, 'default_schema_policy': 'create'",
            literal(&namespace)
        )
    };
    let query = format!(
        "SELECT 'ready' AS state, MAP {{'uri': arn, 'attached_db_type': 'arn', 'identifier_case': 'lowercase'{schema}}} AS result FROM s3tables_get_table_bucket({})",
        literal(&arn)
    );
    single_row("s3tables status", sql::run("s3tables status", &query)?)
}

/// Only deletes an empty bucket, like [`destroy_bucket`].
fn destroy_table_bucket(handle: &Input) -> Result<Rows> {
    let arn = table_bucket_arn(handle, "s3tables destroy")?;
    let query = format!(
        "SELECT status FROM s3tables_delete_table_bucket({}, cascade := false)",
        sql_literal(&map([("arn", arn)]))
    );
    single_row("s3tables destroy", sql::run("s3tables destroy", &query)?)
}

const TABLE_BUCKET_COLUMNS: &str = "MAP {'arn': arn} AS handle, name, arn AS reference, 'ready' AS state";

/// Regions that cannot be read are left out: the list has no place for their errors.
fn list_table_buckets(parameters: &Input) -> Result<Rows> {
    let region = parameters.get("region")?;
    let region = if region.is_empty() {
        region
    } else {
        literal(&region)
    };
    sql::run(
        "s3tables list",
        &format!(
            "SELECT {TABLE_BUCKET_COLUMNS}, MAP {{'region': region, 'name': name, 'type': type, 'created_at': created_at, 'owner_account_id': owner_account_id}} AS metadata FROM s3tables_table_buckets({region}) WHERE error IS NULL"
        ),
    )
}

/// The table buckets of a name, which each region can have one of, or that of an ARN.
fn resolve_table_bucket(name: &Input) -> Result<Rows> {
    if name.0.is_null() {
        return Err(invalid("s3tables resolve: the name must not be NULL"));
    }
    let name = name.0.to_varchar()?;
    let source = if name.starts_with("arn:") {
        format!("s3tables_get_table_bucket({})", literal(&name))
    } else {
        format!(
            "s3tables_table_buckets() WHERE error IS NULL AND name = {}",
            literal(&name)
        )
    };
    sql::run(
        "s3tables resolve",
        &format!("SELECT {TABLE_BUCKET_COLUMNS} FROM {source}"),
    )
}

// Stacks. A template tells how to attach what it creates in outputs whose names begin with
// `DuckDB`: `DuckDBUri`, `DuckDBAttachedDbType`, and others for the options of `ATTACH`.

const CONNECTION_OUTPUT: &str = "DuckDB";

/// The parameter with the hours after which what a stack runs ends by itself, 0 for never.
const DURATION_PARAMETER: &str = "MaxDurationHours";

/// When a stack with such a parameter has ended. A listing deletes what is left of it.
const EXPIRES_TAG: &str = "duckdb-expires-at";

/// The time that a stack may take until its clock starts.
const EXPIRY_MARGIN_MICROS: i64 = 600 * 1_000_000;

const MICROS_PER_HOUR: i64 = 3_600 * 1_000_000;

fn hours(text: &str) -> Option<i64> {
    Value::varchar(text).try_cast(&LogicalType::BIGINT).ok()?.as_i64()
}

/// The end of a stack that is created now, in UTC.
fn expiry(hours: i64) -> Option<String> {
    let end = current_timestamp().checked_add(hours.checked_mul(MICROS_PER_HOUR)?)?;
    let end = Value::timestamp(Timestamp(end));
    Some(end.to_varchar().ok()? + "+00")
}

/// `template` and `region` are for this function, `max_duration` is for the parameter of the
/// template, and all others are parameters of the template too.
fn create_stack(parameters: &Input) -> Result<Rows> {
    const TASK: &str = "aws.cloudformation.stack create";
    let template = parameters.get("template")?;
    if template.is_empty() {
        return Err(invalid(format!(
            "{TASK}: the 'template' param is required (URL or body of a CloudFormation template)"
        )));
    }
    let region = parameters.get("region")?;
    if region.is_empty() {
        return Err(invalid(format!("{TASK}: the 'region' param is required")));
    }
    let mut template_parameters: Vec<_> = parameters
        .entries()?
        .into_iter()
        .filter(|(key, _)| !["template", "region", "max_duration"].contains(&key.as_str()))
        .map(|(key, value)| (Value::varchar(key), value.map_or_else(null_text, Value::varchar)))
        .collect();
    let duration = parameters.get("max_duration")?;
    let given_expiry = if duration.is_empty() {
        None
    } else {
        let expires = match hours(&duration) {
            Some(0) => Some(None),
            Some(hours) if hours > 0 => expiry(hours).map(Some),
            _ => None,
        };
        let expires = expires.ok_or_else(|| {
            invalid(format!(
                "{TASK}: 'max_duration' must be a whole, non-negative number of hours (0 = unbounded), got '{duration}'"
            ))
        })?;
        template_parameters.push((Value::varchar(DURATION_PARAMETER), Value::varchar(duration)));
        Some(expires)
    };
    let mut arguments = format!("{}, region := {}", literal(&template), literal(&region));
    if !template_parameters.is_empty() {
        let parameters = unique_map(template_parameters)?;
        arguments += ", template_parameters := ";
        arguments += &sql_literal(&parameters);
    }
    let expires = if let Some(expires) = given_expiry {
        expires
    } else {
        // The template has the default, which only the service can read.
        let query = format!(
            "SELECT parameters[{}] FROM cloudformation_create_stack({arguments}, dry_run := true)",
            literal(DURATION_PARAMETER)
        );
        let default = sql::first_value(sql::run(TASK, &query)?).filter(|hours| !hours.is_null());
        let default = default.map(|hours| hours.to_varchar()).transpose()?;
        let default = default.and_then(|text| hours(&text)).filter(|hours| *hours > 0);
        default.and_then(expiry)
    };
    let mut tags = vec![(TYPE_TAG, STACK.to_owned())];
    tags.extend(expires.map(|expires| (EXPIRES_TAG, expires)));
    let query = format!(
        "SELECT handle FROM cloudformation_create_stack({arguments}, tags := {})",
        sql_literal(&map(tags))
    );
    single_row(TASK, sql::run(TASK, &query)?)
}

/// `DuckDBAttachedDbType` is the key `attached_db_type`.
fn connection_key(output: &str) -> Option<String> {
    let name = output
        .strip_prefix(CONNECTION_OUTPUT)
        .filter(|name| !name.is_empty())?;
    let mut key = String::with_capacity(name.len() + 4);
    let mut previous = '\0';
    for char in name.chars() {
        if char.is_ascii_uppercase() && (previous.is_ascii_lowercase() || previous.is_ascii_digit()) {
            key.push('_');
        }
        key.push(char.to_ascii_lowercase());
        previous = char;
    }
    Some(key)
}

/// Other outputs than those for the connection are left out: `ATTACH` would take them as options.
fn stack_status(handle: &Input) -> Result<Rows> {
    const TASK: &str = "aws.cloudformation.stack status";
    let query = format!(
        "SELECT CASE WHEN status IN ('CREATE_COMPLETE', 'UPDATE_COMPLETE') THEN 'ready' WHEN status LIKE '%ROLLBACK%' OR status LIKE '%FAILED%' OR status LIKE 'DELETE_%' THEN 'failed' ELSE 'pending' END AS state, outputs FROM cloudformation_describe_stack({})",
        sql_literal(&handle.0)
    );
    let mut rows = single_row(TASK, sql::run(TASK, &query)?)?;
    let mut connection = Vec::new();
    for (output, value) in nullable_entries(&rows[0][1])? {
        if let (Some(key), Some(value)) = (connection_key(&output), value) {
            connection.push((Value::varchar(key), Value::varchar(value)));
        }
    }
    rows[0][1] = unique_map(connection)?;
    Ok(rows)
}

fn destroy_stack(handle: &Input) -> Result<Rows> {
    const TASK: &str = "aws.cloudformation.stack destroy";
    let query = format!(
        "SELECT 'deleting' AS status FROM cloudformation_delete_stack({})",
        sql_literal(&handle.0)
    );
    sql::run(TASK, &query)?;
    Ok(vec![vec![Value::varchar("deleting")]])
}

const STACK_COLUMNS: &str = "MAP {'stack_name': stack_name, 'stack_id': stack_id, 'region': region} AS handle, stack_name AS name, stack_id AS reference, CASE WHEN status IN ('CREATE_COMPLETE', 'UPDATE_COMPLETE') THEN 'ready' WHEN status LIKE 'DELETE_%' THEN 'deleting' WHEN status LIKE '%ROLLBACK%' OR status LIKE '%FAILED%' THEN 'failed' ELSE 'pending' END AS state";

/// Only stacks that were created as a resource are one.
fn is_resource() -> String {
    format!("tags[{}] = {}", literal(TYPE_TAG), literal(STACK))
}

/// Deletes the stacks that have expired, and says so in their state.
fn list_stacks(parameters: &Input) -> Result<Rows> {
    const TASK: &str = "aws.cloudformation.stack list";
    let region = parameters.get("region")?;
    let region = if region.is_empty() {
        region
    } else {
        literal(&region)
    };
    let expires = format!("tags[{}]", literal(EXPIRES_TAG));
    let query = format!(
        "SELECT {STACK_COLUMNS}, MAP {{'stack_status': status, 'creation_time': creation_time, 'last_updated_time': last_updated_time, 'description': description, 'expires_at': {expires}}} AS metadata, status = 'CREATE_COMPLETE' AND __aws__expired({expires}) AS expired FROM cloudformation_describe_stacks({region}) WHERE error IS NULL AND {}",
        is_resource()
    );
    let mut rows = sql::run(TASK, &query)?;
    for row in &mut rows {
        let expired = row.pop().and_then(|expired| expired.as_bool());
        if expired != Some(true) {
            continue;
        }
        let query = format!(
            "SELECT * FROM cloudformation_delete_stack({})",
            sql_literal(&row[0])
        );
        match sql::run(TASK, &query) {
            Ok(_) => row[3] = Value::varchar("deleting"),
            Err(error) if error.kind() == ErrorKind::Interrupt => return Err(error),
            // The next listing tries again.
            Err(_) => {}
        }
    }
    Ok(rows)
}

/// The stacks of a name, which each region can have one of, or that of an ARN:
/// `arn:<partition>:cloudformation:<region>:<account>:stack/<name>/<id>`.
fn resolve_stack(name: &Input) -> Result<Rows> {
    const TASK: &str = "aws.cloudformation.stack resolve";
    if name.0.is_null() {
        return Err(invalid(format!("{TASK}: the name must not be NULL")));
    }
    let name = name.0.to_varchar()?;
    let parts: Vec<_> = name.split(':').collect();
    let source = if let ["arn", _, "cloudformation", region, _, _, ..] = parts[..] {
        format!(
            "cloudformation_describe_stack(MAP {{'stack_id': {}, 'region': {}}}) WHERE {}",
            literal(&name),
            literal(region),
            is_resource()
        )
    } else {
        format!(
            "cloudformation_describe_stacks() WHERE error IS NULL AND stack_name = {} AND {}",
            literal(&name),
            is_resource()
        )
    };
    sql::run(TASK, &format!("SELECT {STACK_COLUMNS} FROM {source}"))
}

/// Whether the time in a tag is over, with a margin. A text that is no time never is.
fn is_expired(time: &[u8]) -> bool {
    Timestamp::parse(time, true)
        .is_ok_and(|(end, _)| current_timestamp().checked_sub(end.0) > Some(EXPIRY_MARGIN_MICROS))
}

pub(super) fn expired_function() -> ScalarFunctionSet {
    fn expired(input: &DataChunk, _: &mut FunctionState, output: &mut Vector) -> Result<()> {
        output.reset_flat(input.len());
        for row in 0..input.len() {
            let time = input.column(0).get_value(row);
            let expired = time.as_bytes().map_or_else(
                || Value::null(LogicalType::BOOLEAN),
                |time| Value::boolean(is_expired(time)),
            );
            output.set_value(row, &expired)?;
        }
        Ok(())
    }
    let mut set = ScalarFunctionSet::new("__aws__expired");
    set.add(ScalarFunction::new(
        "__aws__expired",
        vec![VARCHAR],
        LogicalType::BOOLEAN,
        expired,
    ));
    set
}

// System tables. A resource is either all tables of a kind that a service writes about one
// thing, and then it can be created, or one table that was found.

/// The tables about the objects of a bucket, the only kind that this extension can turn on.
const BUCKET_METADATA: &str = "s3-metadata";

fn create_system_tables(parameters: &Input) -> Result<Rows> {
    const TASK: &str = "aws.system-table create";
    let resource = parameters.get("type")?;
    let region = parameters.get("region")?;
    let bucket = parameters.get("bucket")?;
    let secret = parameters.get("secret")?;
    if resource.is_empty() {
        return Err(invalid(format!(
            "{TASK}: TYPE is required, the resource type whose system tables to enable (see aws_system_table_families())"
        )));
    }
    if region.is_empty() {
        return Err(invalid(format!(
            "{TASK}: REGION is required, system tables are enabled per region"
        )));
    }
    if resource != BUCKET {
        let query = format!(
            "SELECT count(*) FROM aws_system_table_families() WHERE resource_type = {}",
            literal(&resource)
        );
        let known = sql::first_value(sql::run(TASK, &query)?).and_then(|count| count.as_i64());
        if known.unwrap_or_default() == 0 {
            return Err(invalid(format!(
                "{TASK}: no system tables are known for type '{resource}'; aws_system_table_families() lists the known ones"
            )));
        }
        return Err(Error::not_implemented(format!(
            "{TASK}: enabling the system tables of '{resource}' needs an AWS SDK newer than the one this extension was built with; enable them in the owning service (see aws_system_table_families()) and they are listed by SHOW ALL EXTERNAL RESOURCES"
        )));
    }
    if bucket.is_empty() {
        return Err(invalid(format!(
            "{TASK}: BUCKET is required for '{resource}', the general purpose bucket whose objects the journal and inventory tables describe"
        )));
    }
    let query = format!(
        "SELECT table_bucket_arn FROM s3_create_bucket_metadata_configuration({}, region := {}{})",
        literal(&bucket),
        literal(&region),
        secret_argument(&secret, ", ")
    );
    sql::run(TASK, &query)?;
    let mut handle = vec![
        ("family", BUCKET_METADATA.to_owned()),
        ("type", resource),
        ("region", region),
        ("bucket", bucket),
    ];
    if !secret.is_empty() {
        handle.push(("secret", secret));
    }
    Ok(vec![vec![map(handle)]])
}

fn system_table_status(handle: &Input) -> Result<Rows> {
    const TASK: &str = "aws.system-table status";
    let arn = handle.get("arn")?;
    let secret = secret_argument(&handle.get("secret")?, ", ");
    if !arn.is_empty() {
        let (table_bucket, name) = split_table_arn(&arn).ok_or_else(|| {
            invalid(format!(
                "{TASK}: expected a table ARN of the form 'arn:<partition>:s3tables:<region>:<account>:bucket/<bucket>/table/<id>', got '{arn}'"
            ))
        })?;
        let query = format!(
            "SELECT 'ready' AS state, MAP {{'uri': {0}, 'attached_db_type': 'arn', 'default_schema': namespace}} AS result FROM s3tables_tables({0}{secret}) WHERE table_arn = {1}",
            literal(table_bucket),
            literal(&arn)
        );
        let rows = sql::run(TASK, &query)?;
        if rows.is_empty() {
            return Err(Error::new(
                ErrorKind::Io,
                format!("{TASK}: no table with ARN '{arn}' in bucket '{name}'"),
            ));
        }
        return Ok(rows);
    }
    if handle.get("family")? != BUCKET_METADATA {
        return Err(invalid(format!(
            "{TASK}: handle has neither 'arn' nor a known 'family'"
        )));
    }
    let bucket = handle.get("bucket")?;
    let region = handle.get("region")?;
    // The inventory can take long, and is optional: it is told, but not waited for.
    let query = format!(
        "SELECT CASE WHEN journal_status = 'ACTIVE' THEN 'ready' ELSE 'enabling' END AS state, MAP {{'uri': table_bucket_arn, 'attached_db_type': 'arn', 'default_schema': namespace, 'journal': coalesce(journal_status, ''), 'inventory': coalesce(inventory_status, 'disabled')}} AS result FROM s3_bucket_metadata_configuration({}, region := {}{secret})",
        literal(&bucket),
        literal(&region)
    );
    let rows = sql::run(TASK, &query)?;
    if rows.is_empty() {
        return Err(Error::new(
            ErrorKind::Io,
            format!(
                "{TASK}: bucket '{bucket}' in '{region}' has no S3 Metadata configuration (destroyed outside DuckDB?)"
            ),
        ));
    }
    Ok(rows)
}

/// The ARN and the name of the table bucket in the ARN of a table.
fn split_table_arn(arn: &str) -> Option<(&str, &str)> {
    let (table_bucket, table) = arn.split_once("/table/")?;
    let (service, name) = table_bucket.split_once(":bucket/")?;
    let is_table =
        arn.starts_with("arn:") && format!("{service}:").contains(":s3tables:") && !table.is_empty();
    is_table.then_some((table_bucket, name))
}

fn destroy_system_tables(handle: &Input) -> Result<Rows> {
    const TASK: &str = "aws.system-table destroy";
    if !handle.get("arn")?.is_empty() {
        return Err(invalid(format!(
            "{TASK}: a system table is not deleted on its own; destroy the resource that enabled its family, or disable the family in the owning service"
        )));
    }
    if handle.get("family")? != BUCKET_METADATA {
        return Err(invalid(format!("{TASK}: handle has no known 'family'")));
    }
    let query = format!(
        "SELECT status FROM s3_delete_bucket_metadata_configuration({}, region := {}{})",
        literal(&handle.get("bucket")?),
        literal(&handle.get("region")?),
        secret_argument(&handle.get("secret")?, ", ")
    );
    single_row(TASK, sql::run(TASK, &query)?)
}

fn list_system_tables(parameters: &Input) -> Result<Rows> {
    let region = parameters.get("region")?;
    let secret = parameters.get("secret")?;
    let arguments = if region.is_empty() {
        secret_argument(&secret, "")
    } else {
        format!("region := {}{}", literal(&region), secret_argument(&secret, ", "))
    };
    sql::run(
        "aws.system-table list",
        &format!(
            "SELECT MAP {{'arn': table_arn}} AS handle, bucket || '/' || namespace || '/' || name AS name, table_arn AS reference, 'ready' AS state, MAP {{'region': region, 'bucket': bucket, 'namespace': namespace, 'table': name, 'service': service, 'type': coalesce(type, ''), 'managed_by_service': coalesce(managed_by_service, ''), 'created_at': coalesce(created_at, ''), 'modified_at': coalesce(modified_at, '')}} AS metadata FROM aws_system_tables({arguments}) WHERE error IS NULL ORDER BY region, bucket, namespace, name"
        ),
    )
}

pub(super) fn functions() -> Vec<TableFunctionSet> {
    let map = map_type;
    vec![
        callback("__aws__s3__bucket__create", map(), handle_column, create_bucket),
        callback("__aws__s3__bucket__status", map(), status_columns, bucket_status),
        callback(
            "__aws__s3__bucket__destroy",
            map(),
            destroy_columns,
            destroy_bucket,
        ),
        callback("__aws__s3__bucket__list", map(), list_columns, list_buckets),
        callback(
            "__aws__s3tables__bucket__create",
            map(),
            handle_column,
            create_table_bucket,
        ),
        callback(
            "__aws__s3tables__bucket__status",
            map(),
            status_columns,
            table_bucket_status,
        ),
        callback(
            "__aws__s3tables__bucket__destroy",
            map(),
            destroy_columns,
            destroy_table_bucket,
        ),
        callback(
            "__aws__s3tables__bucket__list",
            map(),
            list_columns,
            list_table_buckets,
        ),
        callback(
            "__aws__s3tables__bucket__resolve",
            VARCHAR,
            resolve_columns,
            resolve_table_bucket,
        ),
        callback(
            "__aws__cloudformation__stack__create",
            map(),
            handle_column,
            create_stack,
        ),
        callback(
            "__aws__cloudformation__stack__status",
            map(),
            status_columns,
            stack_status,
        ),
        callback(
            "__aws__cloudformation__stack__destroy",
            map(),
            destroy_columns,
            destroy_stack,
        ),
        callback(
            "__aws__cloudformation__stack__list",
            map(),
            list_columns,
            list_stacks,
        ),
        callback(
            "__aws__cloudformation__stack__resolve",
            VARCHAR,
            resolve_columns,
            resolve_stack,
        ),
        callback(
            "__aws__system_table__create",
            map(),
            handle_column,
            create_system_tables,
        ),
        callback(
            "__aws__system_table__status",
            map(),
            status_columns,
            system_table_status,
        ),
        callback(
            "__aws__system_table__destroy",
            map(),
            destroy_columns,
            destroy_system_tables,
        ),
        callback(
            "__aws__system_table__list",
            map(),
            list_columns,
            list_system_tables,
        ),
    ]
}

pub(crate) fn types() -> [ExternalResourceType; 4] {
    // A stack need not be something to attach, so it is no `catalog`.
    [
        (BUCKET, "storage", "__aws__s3__bucket", false),
        (TABLE_BUCKET, "catalog", "__aws__s3tables__bucket", true),
        (STACK, "storage", "__aws__cloudformation__stack", true),
        (SYSTEM_TABLE, "catalog", "__aws__system_table", false),
    ]
    .map(|(name, kind, functions, resolves)| ExternalResourceType {
        name: name.into(),
        kind: kind.into(),
        create_function: format!("{functions}__create"),
        status_function: format!("{functions}__status"),
        destroy_function: format!("{functions}__destroy"),
        resolve_function: if resolves {
            format!("{functions}__resolve")
        } else {
            String::new()
        },
        list_function: format!("{functions}__list"),
        origin: "extension".into(),
        search_path: String::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::{connection_key, is_expired, split_table_arn};

    #[test]
    fn names_the_options_of_a_stack() {
        for (output, key) in [
            ("DuckDBUri", Some("uri")),
            ("DuckDBURI", Some("uri")),
            ("DuckDBAttachedDbType", Some("attached_db_type")),
            ("DuckDBPort2Name", Some("port2_name")),
            ("DuckDB", None),
            ("Uri", None),
        ] {
            assert_eq!(connection_key(output).as_deref(), key, "{output}");
        }
    }

    #[test]
    fn splits_the_arn_of_a_table() {
        let bucket = "arn:aws:s3tables:r:1:bucket/b";
        assert_eq!(split_table_arn(&format!("{bucket}/table/1")), Some((bucket, "b")));
        for arn in [
            bucket,
            "arn:aws:s3tables:r:1:bucket/b/table/",
            "arn:aws:s3:r:1:bucket/b/table/1",
            "x:aws:s3tables:r:1:bucket/b/table/1",
            "arn:aws:s3tables:r:1:/table/1:bucket/b",
        ] {
            assert_eq!(split_table_arn(arn), None, "{arn}");
        }
    }

    #[test]
    fn expires_only_what_has_a_time() {
        assert!(is_expired(b"2020-01-01 00:00:00+00"));
        assert!(!is_expired(b"9999-01-01 00:00:00+00"));
        for text in ["", "soon", "2020-01-01 00:00:00 Europe/Berlin"] {
            assert!(!is_expired(text.as_bytes()), "{text}");
        }
    }
}
