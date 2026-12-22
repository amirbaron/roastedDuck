//! The functions on the table buckets of S3 Tables, which hold Iceberg tables.

use roastedduck_aws::api::CallError;
use roastedduck_aws::api::s3tables::{Namespace, S3Tables, Table, TableBucket};
use roastedduck_common::{Error, Result};
use roastedduck_function::{TableFunction, TableFunctionBindInput, TableFunctionSet};
use roastedduck_types::{LogicalType, Value};

use super::arguments::{
    Named, map, map_type, null_text, nullable_entries, one_region, optional, regions, set,
};
use super::client::{self, call_error};
use super::identity::{self, DEFAULT_REGIONS};
use super::secret;
use crate::action_function::{Action, Rows, action_function};

const VARCHAR: LogicalType = LogicalType::VARCHAR;
const BOOLEAN: LogicalType = LogicalType::BOOLEAN;
const BIGINT: LogicalType = LogicalType::BIGINT;

/// Signs in with a secret, or with the only one there is if it has no name.
fn access(secret: &str) -> Result<roastedduck_aws::api::Access> {
    let context = client::context()?;
    let credentials = identity::credentials(&identity::find(&context, secret)?, "S3Tables")?;
    client::access(&context, credentials)
}

fn failed(call: &'static str) -> impl FnOnce(CallError) -> Error {
    move |error| {
        call_error(error, |error| {
            format!("S3 Tables {call} failed: {} - {}", error.name, error.message)
        })
    }
}

/// A table bucket: `arn:<partition>:s3tables:<region>:<account>:bucket/<name>`.
struct Bucket {
    arn: String,
    region: String,
    secret: String,
}

impl Bucket {
    /// The bucket that the first argument names by its ARN.
    fn read(function: &str, input: &TableFunctionBindInput<'_>) -> Result<Self> {
        let arn = &input.inputs[0];
        if arn.is_null() {
            return Err(Error::invalid_input(format!(
                "{function}: the table bucket ARN must not be NULL"
            )));
        }
        Self::parse(function, arn.to_varchar()?, input)
    }

    fn parse(function: &str, arn: String, input: &TableFunctionBindInput<'_>) -> Result<Self> {
        let error = |message: String| Error::invalid_input(format!("{function}: {message}"));
        let parts: Vec<_> = arn.split(':').collect();
        let ["arn", _, service, region, _, resource, ..] = parts[..] else {
            return Err(error(format!(
                "expected a table bucket ARN of the form 'arn:<partition>:s3tables:<region>:<account>:bucket/<name>', got '{arn}'"
            )));
        };
        if !service.eq_ignore_ascii_case("s3tables") {
            return Err(error(format!(
                "'{arn}' is an ARN for service '{service}', not 's3tables'"
            )));
        }
        if region.is_empty() {
            return Err(error(format!(
                "table bucket ARN '{arn}' does not specify a region"
            )));
        }
        match resource.strip_prefix("bucket/") {
            None | Some("") => {
                return Err(error(format!(
                    "expected a table *bucket* ARN (resource 'bucket/<name>'), got '{arn}'"
                )));
            }
            // The ARN of a table begins with that of its bucket.
            Some(name) if name.contains('/') => {
                return Err(error(format!(
                    "'{arn}' names an object inside a table bucket, not the bucket itself"
                )));
            }
            Some(_) => {}
        }
        Ok(Self {
            region: region.to_owned(),
            arn,
            secret: Named(input).text("secret")?,
        })
    }

    fn service(&self) -> Result<S3Tables> {
        Ok(S3Tables::new(&access(&self.secret)?, &self.region))
    }
}

fn texts<const N: usize>(names: [&'static str; N]) -> Vec<(&'static str, LogicalType)> {
    names.map(|name| (name, VARCHAR)).to_vec()
}

fn with_secret(mut function: TableFunction) -> TableFunction {
    function.named_parameters.push(("secret".into(), VARCHAR));
    function
}

/// The table buckets of one region, of some, or of all that are open to every account.
fn list_table_buckets() -> TableFunctionSet {
    const NAME: &str = "s3tables_table_buckets";
    let columns = || {
        texts([
            "region",
            "arn",
            "name",
            "owner_account_id",
            "table_bucket_id",
            "type",
            "created_at",
            "error",
        ])
    };
    let mut set = TableFunctionSet::new(NAME);
    for arguments in [Vec::new(), vec![VARCHAR], vec![LogicalType::list(VARCHAR)]] {
        set.add(with_secret(action_function(
            NAME,
            arguments,
            columns,
            move |input| {
                let secret = Named(input).text("secret")?;
                let regions = match input.inputs {
                    [] => DEFAULT_REGIONS.map(str::to_owned).to_vec(),
                    [region] if *region.logical_type() == VARCHAR => {
                        let region = one_region(region, NAME)?;
                        return Ok(Action(Box::new(move || {
                            buckets_of_region(&access(&secret)?, &region)
                        })));
                    }
                    [list, ..] => regions(list, NAME)?,
                };
                Ok(Action(Box::new(move || {
                    let access = access(&secret)?;
                    client::sweep(
                        &regions,
                        move |region| buckets_of_region(&access, region),
                        |region, error| {
                            let mut row = vec![Value::varchar(region)];
                            row.extend(std::iter::repeat_n(null_text(), 6));
                            row.push(client::error_text(error));
                            row
                        },
                    )
                })))
            },
        )));
    }
    set
}

fn buckets_of_region(access: &roastedduck_aws::api::Access, region: &str) -> Result<Rows> {
    let buckets = S3Tables::new(access, region)
        .list_table_buckets()
        .map_err(failed("ListTableBuckets"))?;
    let row = |bucket: &TableBucket| {
        vec![
            Value::varchar(region),
            optional(&bucket.arn),
            optional(&bucket.name),
            optional(&bucket.owner_account_id),
            optional(&bucket.id),
            optional(&bucket.kind),
            Value::varchar(bucket.created_at.to_string()),
            null_text(),
        ]
    };
    Ok(buckets.iter().map(row).collect())
}

fn namespaces_of(service: &S3Tables, bucket: &Bucket) -> Result<Vec<Namespace>> {
    service
        .list_namespaces(&bucket.arn)
        .map_err(failed("ListNamespaces"))
}

fn tables_of(service: &S3Tables, bucket: &Bucket, namespace: &str) -> Result<Vec<Table>> {
    service
        .list_tables(&bucket.arn, namespace)
        .map_err(failed("ListTables"))
}

fn list_namespaces() -> TableFunction {
    const NAME: &str = "s3tables_namespaces";
    let columns = || {
        texts([
            "namespace",
            "namespace_id",
            "created_at",
            "created_by",
            "owner_account_id",
        ])
    };
    with_secret(action_function(NAME, vec![VARCHAR], columns, |input| {
        let bucket = Bucket::read(NAME, input)?;
        Ok(Action(Box::new(move || {
            let namespaces = namespaces_of(&bucket.service()?, &bucket)?;
            let row = |namespace: &Namespace| {
                vec![
                    Value::varchar(&namespace.name),
                    optional(&namespace.id),
                    Value::varchar(namespace.created_at.to_string()),
                    optional(&namespace.created_by),
                    optional(&namespace.owner_account_id),
                ]
            };
            Ok(namespaces.iter().map(row).collect())
        })))
    }))
}

/// The tables of a bucket, of one namespace or of all. The service lists one at a time.
fn list_tables() -> TableFunctionSet {
    const NAME: &str = "s3tables_tables";
    let columns = || {
        texts([
            "namespace",
            "name",
            "type",
            "table_arn",
            "created_at",
            "modified_at",
            "managed_by_service",
            "namespace_id",
        ])
    };
    let mut set = TableFunctionSet::new(NAME);
    for arguments in [vec![VARCHAR], vec![VARCHAR, VARCHAR]] {
        set.add(with_secret(action_function(NAME, arguments, columns, |input| {
            let bucket = Bucket::read(NAME, input)?;
            let namespace = match input.inputs.get(1) {
                None => None,
                Some(namespace) if namespace.is_null() => {
                    return Err(Error::invalid_input(format!(
                        "{NAME}: the namespace must not be NULL"
                    )));
                }
                Some(namespace) => Some(namespace.to_varchar()?),
            };
            if namespace.as_ref().is_some_and(String::is_empty) {
                return Err(Error::invalid_input(format!(
                    "{NAME}: the namespace must not be empty"
                )));
            }
            Ok(Action(Box::new(move || {
                let service = bucket.service()?;
                let namespaces = if let Some(namespace) = &namespace {
                    vec![namespace.clone()]
                } else {
                    let namespaces = namespaces_of(&service, &bucket)?;
                    namespaces.into_iter().map(|namespace| namespace.name).collect()
                };
                let mut rows = Rows::new();
                for namespace in &namespaces {
                    rows.extend(tables_of(&service, &bucket, namespace)?.iter().map(table_row));
                }
                Ok(rows)
            })))
        })));
    }
    set
}

fn table_row(table: &Table) -> Vec<Value> {
    vec![
        Value::varchar(&table.namespace),
        Value::varchar(&table.name),
        optional(&table.kind),
        optional(&table.arn),
        Value::varchar(table.created_at.to_string()),
        Value::varchar(table.modified_at.to_string()),
        optional(&table.managed_by_service),
        optional(&table.namespace_id),
    ]
}

fn create_table_bucket() -> TableFunction {
    const NAME: &str = "s3tables_create_table_bucket";
    let columns = || {
        vec![
            ("handle", map_type()),
            ("arn", VARCHAR),
            ("name", VARCHAR),
            ("region", VARCHAR),
        ]
    };
    let mut function = action_function(NAME, vec![VARCHAR], columns, |input| {
        let name = &input.inputs[0];
        if name.is_null() {
            return Err(Error::invalid_input(format!(
                "{NAME}: the bucket name must not be NULL"
            )));
        }
        let name = name.to_varchar()?;
        if name.is_empty() {
            return Err(Error::invalid_input(format!(
                "{NAME}: the bucket name must not be empty"
            )));
        }
        let named = Named(input);
        let secret = named.text("secret")?;
        let region = secret::region(&named.text("region")?, "")?;
        if region.is_empty() {
            return Err(Error::invalid_input(format!(
                "{NAME}: no region — pass region := or set s3_region / AWS_REGION"
            )));
        }
        let mut tags = vec![
            ("created-by".to_owned(), "duckdb".to_owned()),
            (
                "duckdb-version".to_owned(),
                crate::Database::library_version().to_owned(),
            ),
        ];
        for (key, value) in named.entries("tags")? {
            set(&mut tags, &key, value);
        }
        let dry_run = named.flag("dry_run") == Some(true);
        Ok(Action(Box::new(move || {
            let (handle, arn) = if dry_run {
                (Value::null(map_type()), null_text())
            } else {
                let tags = tags.iter().map(|(key, value)| (key.as_str(), value.as_str()));
                let arn = S3Tables::new(&access(&secret)?, &region)
                    .create_table_bucket(&name, tags)
                    .map_err(failed("CreateTableBucket"))?;
                (map([("arn", &arn)]), Value::varchar(arn))
            };
            Ok(vec![vec![
                handle,
                arn,
                Value::varchar(&name),
                Value::varchar(&region),
            ]])
        })))
    });
    function.named_parameters = vec![
        ("region".into(), VARCHAR),
        ("tags".into(), map_type()),
        ("secret".into(), VARCHAR),
        ("dry_run".into(), BOOLEAN),
    ];
    function
}

fn get_table_bucket() -> TableFunction {
    const NAME: &str = "s3tables_get_table_bucket";
    let columns = || {
        texts([
            "arn",
            "name",
            "region",
            "owner_account_id",
            "table_bucket_id",
            "type",
            "created_at",
        ])
    };
    with_secret(action_function(NAME, vec![VARCHAR], columns, |input| {
        let bucket = Bucket::read(NAME, input)?;
        Ok(Action(Box::new(move || {
            let found = bucket
                .service()?
                .table_bucket(&bucket.arn)
                .map_err(failed("GetTableBucket"))?;
            Ok(vec![vec![
                Value::varchar(found.arn),
                Value::varchar(found.name),
                Value::varchar(&bucket.region),
                Value::varchar(found.owner_account_id),
                Value::varchar(found.id),
                Value::varchar(found.kind),
                Value::varchar(found.created_at.to_string()),
            ]])
        })))
    }))
}

/// Where the metadata of a table is, from which it can be read without a catalog.
fn metadata_location() -> TableFunction {
    const NAME: &str = "s3tables_table_metadata_location";
    let columns = || texts(["metadata_location", "warehouse_location", "version_token"]);
    let arguments = vec![VARCHAR, VARCHAR, VARCHAR];
    with_secret(action_function(NAME, arguments, columns, |input| {
        if input.inputs.iter().any(Value::is_null) {
            return Err(Error::invalid_input(format!(
                "{NAME}: arguments must not be NULL"
            )));
        }
        let bucket = Bucket::read(NAME, input)?;
        let namespace = input.inputs[1].to_varchar()?;
        let table = input.inputs[2].to_varchar()?;
        if namespace.is_empty() || table.is_empty() {
            return Err(Error::invalid_input(format!(
                "{NAME}: the namespace and name must not be empty"
            )));
        }
        Ok(Action(Box::new(move || {
            let location = bucket
                .service()?
                .metadata_location(&bucket.arn, &namespace, &table)
                .map_err(failed("GetTableMetadataLocation"))?;
            Ok(vec![vec![
                optional(&location.metadata_location),
                Value::varchar(location.warehouse_location),
                Value::varchar(location.version_token),
            ]])
        })))
    }))
}

fn table_bucket_tags() -> TableFunction {
    const NAME: &str = "s3tables_table_bucket_tags";
    with_secret(action_function(
        NAME,
        vec![VARCHAR],
        || texts(["key", "value"]),
        |input| {
            let bucket = Bucket::read(NAME, input)?;
            Ok(Action(Box::new(move || {
                let tags = bucket
                    .service()?
                    .tags(&bucket.arn)
                    .map_err(failed("ListTagsForResource"))?;
                Ok(tags
                    .iter()
                    .map(|(key, value)| vec![Value::varchar(key), Value::varchar(value)])
                    .collect())
            })))
        },
    ))
}

/// What the seal of a bucket denies: to write, but not to delete or to change the policy. If
/// this process died, the owner could still empty and unlock the bucket.
const SEALED_ACTIONS: [&str; 10] = [
    "s3tables:CreateNamespace",
    "s3tables:CreateTable",
    "s3tables:PutTableData",
    "s3tables:UpdateTableMetadataLocation",
    "s3tables:RenameTable",
    "s3tables:PutTableBucketReplication",
    "s3tables:PutTableReplication",
    "s3tables:PutTablePolicy",
    "s3tables:PutTableBucketMaintenanceConfiguration",
    "s3tables:PutTableMaintenanceConfiguration",
];

/// The policy that keeps others from writing to a bucket while it is emptied.
fn seal(arn: &str) -> String {
    let actions = SEALED_ACTIONS.map(|action| format!("\"{action}\"")).join(", ");
    format!(
        "{{\"Version\":\"2012-10-17\",\"Statement\":[{{\"Sid\":\"DuckDBTeardownSeal\",\"Effect\":\"Deny\",\"Principal\":\"*\",\"Action\":[{actions}],\"Resource\":[\"{arn}\",\"{arn}/table/*\"]}}]}}"
    )
}

/// What was, or would be, deleted along with a bucket.
#[derive(Default)]
struct Contents {
    tables: usize,
    namespaces: usize,
}

struct Deletion {
    bucket: Bucket,
    cascade: bool,
    seal: bool,
    dry_run: bool,
}

impl Deletion {
    fn read(function: &str, input: &TableFunctionBindInput<'_>) -> Result<Self> {
        let given = &input.inputs[0];
        let bucket = if *given.logical_type() == map_type() && !given.is_null() {
            let arn = nullable_entries(given)?
                .into_iter()
                .find_map(|(key, value)| value.filter(|_| key == "arn"))
                .ok_or_else(|| Error::invalid_input(format!("{function}: handle is missing 'arn'")))?;
            Bucket::parse(function, arn, input)?
        } else {
            Bucket::read(function, input)?
        };
        let named = Named(input);
        Ok(Self {
            bucket,
            cascade: named.flag("cascade") == Some(true),
            seal: named.flag("seal") != Some(false),
            dry_run: named.flag("dry_run") == Some(true),
        })
    }

    fn run(&self) -> Result<Rows> {
        let bucket = &self.bucket;
        let access = access(&bucket.secret)?;
        let service = S3Tables::new(&access, &bucket.region);
        if self.dry_run {
            let contents = self.count(&service)?;
            let is_empty = contents.tables == 0 && contents.namespaces == 0;
            let warning = if self.cascade || is_empty {
                ""
            } else {
                "bucket is not empty and cascade := false, so the delete would fail"
            };
            return Ok(row("dry_run", false, &contents, warning));
        }
        let (sealed, warning) = if self.cascade && self.seal {
            self.put_seal(&service)?
        } else {
            (false, String::new())
        };
        let delete = || {
            let contents = if self.cascade {
                self.empty(&service)?
            } else {
                Contents::default()
            };
            service
                .delete_table_bucket(&bucket.arn)
                .map_err(failed("DeleteTableBucket"))?;
            Ok(contents)
        };
        let contents = delete().inspect_err(|error| {
            // A bucket that stays has to be as it was. If this fails too, the first error counts.
            if sealed {
                let access = client::cleanup_access(&access, error);
                let _ = S3Tables::new(&access, &bucket.region).delete_bucket_policy(&bucket.arn);
            }
        })?;
        Ok(row("deleted", sealed, &contents, &warning))
    }

    fn count(&self, service: &S3Tables) -> Result<Contents> {
        let namespaces = namespaces_of(service, &self.bucket)?;
        let mut contents = Contents {
            tables: 0,
            namespaces: namespaces.len(),
        };
        for namespace in &namespaces {
            contents.tables += tables_of(service, &self.bucket, &namespace.name)?.len();
        }
        Ok(contents)
    }

    /// Seals the bucket, unless it has a policy, which is not ours to replace. Without a seal the
    /// bucket can still be emptied, and the warning says so.
    fn put_seal(&self, service: &S3Tables) -> Result<(bool, String)> {
        let arn = &self.bucket.arn;
        match service.bucket_policy(arn) {
            Ok(_) => {
                return Ok((
                    false,
                    "table bucket already has a resource policy, so it was not sealed: a concurrent writer could add a table while it is being emptied".into(),
                ));
            }
            Err(CallError::Failed(error)) if error.name.contains("NotFound") => {}
            Err(error) => return Err(failed("GetTableBucketPolicy")(error)),
        }
        match service.put_bucket_policy(arn, &seal(arn)) {
            Ok(()) => Ok((true, String::new())),
            Err(CallError::Failed(error)) => Ok((
                false,
                format!(
                    "could not seal the table bucket ({}): emptying it unsealed",
                    error.name
                ),
            )),
            Err(error) => Err(failed("PutTableBucketPolicy")(error)),
        }
    }

    fn empty(&self, service: &S3Tables) -> Result<Contents> {
        let arn = &self.bucket.arn;
        let mut deleted = Contents::default();
        for namespace in &namespaces_of(service, &self.bucket)? {
            for table in &tables_of(service, &self.bucket, &namespace.name)? {
                service
                    .delete_table(arn, &namespace.name, &table.name)
                    .map_err(failed("DeleteTable"))?;
                deleted.tables += 1;
            }
            service
                .delete_namespace(arn, &namespace.name)
                .map_err(failed("DeleteNamespace"))?;
            deleted.namespaces += 1;
        }
        Ok(deleted)
    }
}

fn row(status: &str, sealed: bool, contents: &Contents, warning: &str) -> Rows {
    let count = |count: usize| Value::bigint(i64::try_from(count).unwrap_or(i64::MAX));
    vec![vec![
        Value::varchar(status),
        Value::boolean(sealed),
        count(contents.tables),
        count(contents.namespaces),
        optional(warning),
    ]]
}

fn delete_table_bucket() -> TableFunctionSet {
    const NAME: &str = "s3tables_delete_table_bucket";
    let columns = || {
        vec![
            ("status", VARCHAR),
            ("sealed", BOOLEAN),
            ("deleted_tables", BIGINT),
            ("deleted_namespaces", BIGINT),
            ("warning", VARCHAR),
        ]
    };
    let mut set = TableFunctionSet::new(NAME);
    for argument in [VARCHAR, map_type()] {
        let mut function = action_function(NAME, vec![argument], columns, |input| {
            let deletion = Deletion::read(NAME, input)?;
            Ok(Action(Box::new(move || deletion.run())))
        });
        function.named_parameters = vec![
            ("cascade".into(), BOOLEAN),
            ("seal".into(), BOOLEAN),
            ("secret".into(), VARCHAR),
            ("dry_run".into(), BOOLEAN),
        ];
        set.add(function);
    }
    set
}

pub(super) fn functions() -> Vec<TableFunctionSet> {
    vec![
        list_table_buckets(),
        super::single(list_namespaces()),
        list_tables(),
        super::single(create_table_bucket()),
        super::single(get_table_bucket()),
        super::single(metadata_location()),
        super::single(table_bucket_tags()),
        delete_table_bucket(),
    ]
}
