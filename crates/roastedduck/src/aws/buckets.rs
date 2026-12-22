//! The functions on buckets of S3.

use std::collections::BTreeMap;

use roastedduck_aws::api::s3::{BATCH_SIZE, BUCKET_REGION, ObjectVersion, S3, VersionMarker};
use roastedduck_aws::api::{Access, ApiError, CallError};
use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_function::{TableFunction, TableFunctionBindInput, TableFunctionSet};
use roastedduck_types::{LogicalType, Timestamp, Value};

use super::arguments::{Named, map, map_type, null_text, nullable_entries, optional};
use super::client::{self, call_error};
use super::{identity, secret};
use crate::action_function::{Action, Rows, action_function};

const VARCHAR: LogicalType = LogicalType::VARCHAR;
const BOOLEAN: LogicalType = LogicalType::BOOLEAN;
const BIGINT: LogicalType = LogicalType::BIGINT;

/// The region for which a request names no region, and must not.
const FIRST_REGION: &str = "us-east-1";

type Tags = BTreeMap<String, String>;
type Columns = Vec<(&'static str, LogicalType)>;
type Options = Vec<(String, LogicalType)>;

/// The options of a call. One that is given must not be NULL, nor an empty text.
struct Given<'a> {
    function: &'static str,
    named: Named<'a>,
}

impl<'a> Given<'a> {
    const fn new(function: &'static str, input: &'a TableFunctionBindInput<'a>) -> Self {
        Self {
            function,
            named: Named(input),
        }
    }

    fn error(&self, message: &str) -> Error {
        Error::invalid_input(format!("{}: {message}", self.function))
    }

    fn get(&self, name: &str) -> Result<Option<&Value>> {
        match self.named.given(name) {
            Some(value) if value.is_null() => Err(self.error(&format!("{name} must not be NULL"))),
            value => Ok(value),
        }
    }

    /// Empty if it was not given.
    fn text(&self, name: &str) -> Result<String> {
        let Some(value) = self.get(name)? else {
            return Ok(String::new());
        };
        let text = value.to_varchar()?;
        if text.is_empty() {
            return Err(self.error(&format!("{name} must not be empty")));
        }
        Ok(text)
    }

    fn flag(&self, name: &str) -> Result<Option<bool>> {
        Ok(self.get(name)?.and_then(Value::as_bool))
    }

    /// The tags to set, and to remove if their value is NULL.
    fn tags(&self) -> Result<BTreeMap<String, Option<String>>> {
        let Some(tags) = self.get("tags")? else {
            return Ok(BTreeMap::new());
        };
        if tags.children().unwrap_or_default().iter().any(|tag| {
            tag.children()
                .and_then(<[Value]>::first)
                .is_none_or(Value::is_null)
        }) {
            return Err(self.error("tag keys must not be NULL"));
        }
        nullable_entries(tags).map(|tags| tags.into_iter().collect())
    }

    fn settings(&self) -> Result<Settings> {
        Ok(Settings {
            versioning: self.flag("versioning")?,
            block_public_access: self.flag("block_public_access")?,
        })
    }

    /// The first argument as the name of a bucket.
    fn name(&self, name: &Value) -> Result<String> {
        if name.is_null() {
            return Err(self.error("the bucket name must not be NULL"));
        }
        let name = name.to_varchar()?;
        if name.is_empty() {
            return Err(self.error("the bucket name must not be empty"));
        }
        Ok(name)
    }

    /// The bucket that the first argument names, or that `s3_create_bucket` returned.
    fn bucket(&self) -> Result<Bucket> {
        let given = &self.named.0.inputs[0];
        let mut region = String::new();
        let name = if *given.logical_type() == map_type() && !given.is_null() {
            let mut name = String::new();
            for (key, value) in nullable_entries(given)? {
                match (key.as_str(), value) {
                    ("name", Some(value)) => name = value,
                    ("region", Some(value)) => region = value,
                    _ => {}
                }
            }
            if name.is_empty() {
                return Err(self.error("handle is missing 'name'"));
            }
            name
        } else {
            self.name(given)?
        };
        let other_region = self.text("region")?;
        if !other_region.is_empty() {
            region = other_region;
        }
        Ok(Bucket {
            name,
            region,
            secret: self.text("secret")?,
        })
    }
}

/// What to change in a bucket; a setting that is not given stays as it is.
struct Settings {
    versioning: Option<bool>,
    block_public_access: Option<bool>,
}

/// Who asks S3, and where the first request goes.
struct Session {
    access: Access,
    /// Empty if nothing says it.
    region: String,
}

impl Session {
    fn open(secret: &str, region: &str) -> Result<Self> {
        let context = client::context()?;
        let secret = identity::find(&context, secret)?;
        let credentials = identity::credentials(&secret, "S3")?;
        let region = if region.is_empty() {
            secret::region(
                &identity::field(&secret, "region")?,
                &roastedduck_aws::sdk_profile(),
            )?
        } else {
            region.to_owned()
        };
        Ok(Self {
            access: client::access(&context, credentials)?,
            region,
        })
    }

    fn first_region(&self) -> &str {
        if self.region.is_empty() {
            FIRST_REGION
        } else {
            &self.region
        }
    }
}

/// A bucket as a call names it. The region is where to ask for the bucket's own one.
struct Bucket {
    name: String,
    region: String,
    secret: String,
}

impl Bucket {
    /// Opens the bucket in the region it is in. S3 names that also when it refuses the request.
    fn locate(&self) -> Result<Located<'_>> {
        let session = Session::open(&self.secret, &self.region)?;
        let hint = match S3::new(&session.access, session.first_region()).head_bucket(&self.name) {
            Ok(region) => region,
            Err(CallError::Failed(error)) => match error.header(BUCKET_REGION) {
                Some(region) if !region.is_empty() => Some(region.to_owned()),
                _ if error.status == 404 => {
                    let name = &self.name;
                    return Err(io_error(format!(
                        "S3 HeadBucket failed: NoSuchBucket - bucket '{name}' does not exist"
                    )));
                }
                _ => return Err(failed("HeadBucket")(error.into())),
            },
            Err(error) => return Err(failed("HeadBucket")(error)),
        };
        let region = hint
            .filter(|region| !region.is_empty())
            .unwrap_or_else(|| session.first_region().to_owned());
        Ok(Located {
            name: &self.name,
            s3: S3::new(&session.access, &region),
            region,
        })
    }
}

/// A bucket and the region it is in.
struct Located<'a> {
    name: &'a str,
    region: String,
    s3: S3,
}

impl Located<'_> {
    fn tags(&self) -> Result<Tags> {
        let tags = self.s3.tags(self.name).map_err(failed("GetBucketTagging"))?;
        Ok(tags.unwrap_or_default().into_iter().collect())
    }

    /// Hands out all versions of all objects, at most [`BATCH_SIZE`] at a time.
    fn for_each_batch(&self, mut use_batch: impl FnMut(&[ObjectVersion]) -> Result<()>) -> Result<()> {
        let mut after = VersionMarker::default();
        loop {
            let page = self
                .s3
                .list_versions(self.name, &after)
                .map_err(failed("ListObjectVersions"))?;
            page.versions.chunks(BATCH_SIZE).try_for_each(&mut use_batch)?;
            match page.next {
                None => return Ok(()),
                Some(next) if next == after => {
                    return Err(io_error(
                        "S3 ListObjectVersions returned a repeated continuation marker".into(),
                    ));
                }
                Some(next) => after = next,
            }
        }
    }

    fn count_objects(&self) -> Result<usize> {
        let mut count = 0;
        self.for_each_batch(|batch| {
            count += batch.len();
            Ok(())
        })?;
        Ok(count)
    }

    /// Deletes all versions of all objects and returns their number.
    fn empty(&self) -> Result<usize> {
        let mut deleted = 0;
        self.for_each_batch(|batch| {
            let failures = self
                .s3
                .delete_versions(self.name, batch)
                .map_err(failed("DeleteObjects"))?;
            if let Some(first) = failures.first() {
                return Err(io_error(format!(
                    "S3 DeleteObjects failed for {} of {} objects after deleting {deleted}; first: '{}' {} - {}",
                    failures.len(),
                    batch.len(),
                    first.key,
                    first.code,
                    first.message
                )));
            }
            deleted += batch.len();
            Ok(())
        })?;
        Ok(deleted)
    }
}

fn io_error(message: String) -> Error {
    Error::new(ErrorKind::Io, message)
}

/// An answer without a body, as to `HEAD`, does not name its error.
fn failed(call: &'static str) -> impl FnOnce(CallError) -> Error {
    move |error| {
        call_error(
            error,
            |ApiError {
                 name,
                 message,
                 status,
                 ..
             }| {
                if name.is_empty() {
                    format!("S3 {call} failed: HTTP {status} - {message}")
                } else {
                    format!("S3 {call} failed: {name} - {message}")
                }
            },
        )
    }
}

/// S3 has no request for an empty set of tags.
fn put_tags(s3: &S3, bucket: &str, tags: &Tags) -> Result<()> {
    if tags.is_empty() {
        return s3.delete_tags(bucket).map_err(failed("DeleteBucketTagging"));
    }
    s3.put_tags(
        bucket,
        tags.iter().map(|(key, value)| (key.as_str(), value.as_str())),
    )
    .map_err(failed("PutBucketTagging"))
}

fn put_versioning(s3: &S3, bucket: &str, enabled: bool) -> Result<()> {
    s3.put_versioning(bucket, enabled)
        .map_err(failed("PutBucketVersioning"))
}

fn put_public_access_block(s3: &S3, bucket: &str, blocked: bool) -> Result<()> {
    s3.put_public_access_block(bucket, blocked)
        .map_err(failed("PutPublicAccessBlock"))
}

/// The ARN of a bucket does not say its region, but the partition that the region is in.
fn arn(bucket: &str, region: &str) -> Value {
    let partition = if region.starts_with("cn-") {
        "aws-cn"
    } else if region.starts_with("us-gov-") {
        "aws-us-gov"
    } else {
        "aws"
    };
    Value::varchar(format!("arn:{partition}:s3:::{bucket}"))
}

fn null_flag() -> Value {
    Value::null(BOOLEAN)
}

fn count_value(count: usize) -> Value {
    Value::bigint(i64::try_from(count).unwrap_or(i64::MAX))
}

/// A function that acts on buckets if DuckDB may reach outside. `doing` says what it does.
fn bucket_function(
    name: &'static str,
    doing: &'static str,
    arguments: Vec<LogicalType>,
    options: Options,
    columns: fn() -> Columns,
    bind: impl Fn(&Given<'_>) -> Result<Action> + Send + Sync + 'static,
) -> TableFunction {
    let mut function = action_function(name, arguments, columns, move |input| {
        let action = bind(&Given::new(name, input))?;
        Ok(Action(Box::new(move || {
            if !roastedduck_function::file_system::external_access_enabled() {
                return Err(Error::new(
                    ErrorKind::Permission,
                    format!("{name}: {doing} is disabled through configuration"),
                ));
            }
            (action.0)()
        })))
    });
    function.named_parameters = options;
    function
}

/// A function on a bucket, which its name or its handle stands for.
fn on_bucket(
    name: &'static str,
    doing: &'static str,
    options: fn() -> Options,
    columns: fn() -> Columns,
    bind: impl Fn(&Given<'_>) -> Result<Action> + Clone + Send + Sync + 'static,
) -> TableFunctionSet {
    let mut set = TableFunctionSet::new(name);
    for argument in [VARCHAR, map_type()] {
        set.add(bucket_function(
            name,
            doing,
            vec![argument],
            options(),
            columns,
            bind.clone(),
        ));
    }
    set
}

fn region_and_secret() -> Options {
    vec![("region".into(), VARCHAR), ("secret".into(), VARCHAR)]
}

fn list_buckets() -> TableFunction {
    bucket_function(
        "s3_buckets",
        "listing S3 buckets",
        Vec::new(),
        region_and_secret(),
        || {
            vec![
                ("name", VARCHAR),
                ("region", VARCHAR),
                ("created_at", LogicalType::TIMESTAMP_TZ),
            ]
        },
        |given| {
            let region = given.text("region")?;
            let secret = given.text("secret")?;
            Ok(Action(Box::new(move || all_buckets(&secret, &region))))
        },
    )
}

/// The buckets of all regions if none is given: the region of a secret is no filter.
fn all_buckets(secret: &str, region: &str) -> Result<Rows> {
    let session = Session::open(secret, region)?;
    let s3 = S3::new(&session.access, session.first_region());
    let mut rows = Vec::new();
    let mut token = String::new();
    loop {
        let page = s3
            .list_buckets(Some(region).filter(|region| !region.is_empty()), &token)
            .map_err(failed("ListBuckets"))?;
        let text = |text: Option<String>| text.map_or_else(null_text, Value::varchar);
        rows.extend(page.buckets.into_iter().map(|bucket| {
            let created_at = bucket.created_at.map_or_else(
                || Value::null(LogicalType::TIMESTAMP_TZ),
                |time| Value::timestamp_tz(Timestamp(time.0.saturating_mul(1_000_000))),
            );
            vec![text(bucket.name), text(bucket.region), created_at]
        }));
        if page.continuation_token.is_empty() {
            return Ok(rows);
        }
        if page.continuation_token == token {
            return Err(io_error(
                "S3 ListBuckets returned a repeated continuation token".into(),
            ));
        }
        token = page.continuation_token;
    }
}

struct NewBucket {
    name: String,
    region: String,
    secret: String,
    tags: Tags,
    settings: Settings,
    dry_run: bool,
}

impl NewBucket {
    fn read(given: &Given<'_>) -> Result<Self> {
        let name = given.name(&given.named.0.inputs[0])?;
        let region = given.text("region")?;
        let secret = given.text("secret")?;
        let mut tags = Tags::new();
        for (key, value) in given.tags()? {
            let value = value.ok_or_else(|| {
                given.error(&format!(
                    "tag '{key}' has a NULL value; use '' for an empty value"
                ))
            })?;
            tags.insert(key, value);
        }
        Ok(Self {
            name,
            region,
            secret,
            tags,
            settings: given.settings()?,
            dry_run: given.flag("dry_run")? == Some(true),
        })
    }

    fn create(&self) -> Result<Rows> {
        let Session { access, region } = Session::open(&self.secret, &self.region)?;
        if region.is_empty() {
            return Err(Error::invalid_input(
                "s3_create_bucket: no region resolved; pass region :=, set REGION on the secret, or set s3_region / AWS_REGION",
            ));
        }
        let name = Value::varchar(&self.name);
        if self.dry_run {
            let handle = Value::null(map_type());
            return Ok(vec![vec![handle, name, Value::varchar(region), null_text()]]);
        }
        let s3 = S3::new(&access, &region);
        if region == FIRST_REGION {
            self.check_is_new(&s3)?;
        }
        s3.create_bucket(&self.name).map_err(failed("CreateBucket"))?;
        self.configure(&s3)
            .map_err(|error| self.remove(&access, &region, error))?;
        let handle = map([("name", &self.name), ("region", &region)]);
        let arn = arn(&self.name, &region);
        Ok(vec![vec![handle, name, Value::varchar(region), arn]])
    }

    /// Every region but the first refuses to create a bucket that the account has. There the
    /// bucket would seem new: it would be configured again, and deleted if that fails.
    fn check_is_new(&self, s3: &S3) -> Result<()> {
        let name = &self.name;
        match s3.head_bucket(name) {
            Ok(_) => Err(io_error(format!(
                "S3 CreateBucket refused: bucket '{name}' already exists"
            ))),
            Err(CallError::Failed(error)) if error.status == 404 => Ok(()),
            Err(error) => Err(call_error(error, |error| {
                format!(
                    "S3 CreateBucket refused: bucket '{name}' may already exist (HeadBucket answered HTTP {}, not 404) and us-east-1 would reuse it",
                    error.status
                )
            })),
        }
    }

    fn configure(&self, s3: &S3) -> Result<()> {
        let mut tags = self.tags.clone();
        for (key, value) in [
            ("created-by", "duckdb"),
            ("duckdb-version", crate::Database::library_version()),
        ] {
            tags.entry(key.to_owned()).or_insert_with(|| value.to_owned());
        }
        put_tags(s3, &self.name, &tags)?;
        if self.settings.versioning == Some(true) {
            put_versioning(s3, &self.name, true)?;
        }
        match self.settings.block_public_access {
            Some(blocked) => put_public_access_block(s3, &self.name, blocked),
            None => Ok(()),
        }
    }

    /// Removes a bucket that is not what was asked for, so that the statement can be tried again.
    fn remove(&self, access: &Access, region: &str, error: Error) -> Error {
        let s3 = S3::new(&client::cleanup_access(access, &error), region);
        let Err(cleanup) = s3.delete_bucket(&self.name) else {
            return error;
        };
        let cause = match cleanup {
            CallError::Failed(error) => error.name,
            CallError::Interrupted => String::new(),
        };
        io_error(format!(
            "{}; bucket '{}' was created but could not be removed again ({cause})",
            error.raw_message(),
            self.name
        ))
    }
}

fn create_bucket() -> TableFunction {
    bucket_function(
        "s3_create_bucket",
        "creating S3 buckets",
        vec![VARCHAR],
        vec![
            ("region".into(), VARCHAR),
            ("tags".into(), map_type()),
            ("versioning".into(), BOOLEAN),
            ("block_public_access".into(), BOOLEAN),
            ("secret".into(), VARCHAR),
            ("dry_run".into(), BOOLEAN),
        ],
        || {
            vec![
                ("handle", map_type()),
                ("name", VARCHAR),
                ("region", VARCHAR),
                ("arn", VARCHAR),
            ]
        },
        |given| {
            let bucket = NewBucket::read(given)?;
            Ok(Action(Box::new(move || bucket.create())))
        },
    )
}

fn get_bucket() -> TableFunctionSet {
    on_bucket(
        "s3_get_bucket",
        "reading S3 bucket configuration",
        region_and_secret,
        || {
            vec![
                ("name", VARCHAR),
                ("region", VARCHAR),
                ("arn", VARCHAR),
                ("versioning", VARCHAR),
                ("block_public_access", BOOLEAN),
            ]
        },
        |given| {
            let bucket = given.bucket()?;
            Ok(Action(Box::new(move || {
                let bucket = bucket.locate()?;
                let versioning = bucket
                    .s3
                    .versioning(bucket.name)
                    .map_err(failed("GetBucketVersioning"))?;
                let blocked = bucket
                    .s3
                    .blocks_public_access(bucket.name)
                    .map_err(failed("GetPublicAccessBlock"))?;
                Ok(vec![vec![
                    Value::varchar(bucket.name),
                    Value::varchar(&bucket.region),
                    arn(bucket.name, &bucket.region),
                    versioning.map_or_else(null_text, Value::varchar),
                    blocked.map_or_else(null_flag, Value::boolean),
                ]])
            })))
        },
    )
}

fn bucket_tags() -> TableFunctionSet {
    on_bucket(
        "s3_bucket_tags",
        "reading S3 bucket tags",
        region_and_secret,
        || vec![("key", VARCHAR), ("value", VARCHAR)],
        |given| {
            let bucket = given.bucket()?;
            Ok(Action(Box::new(move || {
                let tags = bucket.locate()?.tags()?;
                Ok(tags
                    .iter()
                    .map(|(key, value)| vec![Value::varchar(key), Value::varchar(value)])
                    .collect())
            })))
        },
    )
}

struct BucketUpdate {
    bucket: Bucket,
    /// NULL removes a tag.
    tags: BTreeMap<String, Option<String>>,
    settings: Settings,
    dry_run: bool,
}

impl BucketUpdate {
    fn read(given: &Given<'_>) -> Result<Self> {
        let update = Self {
            bucket: given.bucket()?,
            tags: given.tags()?,
            settings: given.settings()?,
            dry_run: given.flag("dry_run")? == Some(true),
        };
        let Settings {
            versioning,
            block_public_access,
        } = update.settings;
        if update.tags.is_empty() && versioning.is_none() && block_public_access.is_none() {
            return Err(given.error(
                "no change requested; pass a non-empty tags :=, versioning := or block_public_access :=",
            ));
        }
        Ok(update)
    }

    /// Makes the changes one after the other. The first failure ends it, and what is changed
    /// by then stays.
    fn apply(&self) -> Result<Rows> {
        let bucket = self.bucket.locate()?;
        let Located { name, region, s3 } = &bucket;
        let mut new_tags = Value::null(map_type());
        if !self.tags.is_empty() {
            let mut tags = bucket.tags()?;
            for (key, value) in &self.tags {
                match value {
                    Some(value) => drop(tags.insert(key.clone(), value.clone())),
                    None => drop(tags.remove(key)),
                }
            }
            if !self.dry_run {
                put_tags(s3, name, &tags)?;
            }
            new_tags = map(tags);
        }
        let Settings {
            versioning,
            block_public_access,
        } = self.settings;
        if !self.dry_run {
            if let Some(enabled) = versioning {
                put_versioning(s3, name, enabled)?;
            }
            if let Some(blocked) = block_public_access {
                put_public_access_block(s3, name, blocked)?;
            }
        }
        Ok(vec![vec![
            Value::varchar(if self.dry_run { "dry_run" } else { "updated" }),
            Value::varchar(name),
            Value::varchar(region),
            new_tags,
            versioning.map_or_else(null_text, |enabled| {
                Value::varchar(if enabled { "Enabled" } else { "Suspended" })
            }),
            block_public_access.map_or_else(null_flag, Value::boolean),
        ]])
    }
}

fn update_bucket() -> TableFunctionSet {
    on_bucket(
        "s3_update_bucket",
        "updating S3 buckets",
        || {
            vec![
                ("tags".into(), map_type()),
                ("versioning".into(), BOOLEAN),
                ("block_public_access".into(), BOOLEAN),
                ("region".into(), VARCHAR),
                ("secret".into(), VARCHAR),
                ("dry_run".into(), BOOLEAN),
            ]
        },
        || {
            vec![
                ("status", VARCHAR),
                ("name", VARCHAR),
                ("region", VARCHAR),
                ("tags", map_type()),
                ("versioning", VARCHAR),
                ("block_public_access", BOOLEAN),
            ]
        },
        |given| {
            let update = BucketUpdate::read(given)?;
            Ok(Action(Box::new(move || update.apply())))
        },
    )
}

/// Deletes a bucket, with all its objects first if `cascade` is set. Nothing keeps others from
/// writing meanwhile: a policy that did would lock out the owner too if this process died.
fn delete(bucket: &Bucket, cascade: bool, dry_run: bool) -> Result<Rows> {
    let bucket = bucket.locate()?;
    let row = |status: &str, objects: usize, warning: &str| {
        vec![vec![
            Value::varchar(status),
            Value::varchar(bucket.name),
            Value::varchar(&bucket.region),
            count_value(objects),
            optional(warning),
        ]]
    };
    if dry_run {
        let objects = bucket.count_objects()?;
        let warning = if cascade || objects == 0 {
            ""
        } else {
            "bucket is not empty and cascade := false, so the delete would fail"
        };
        return Ok(row("dry_run", objects, warning));
    }
    let objects = if cascade { bucket.empty()? } else { 0 };
    bucket.s3.delete_bucket(bucket.name).map_err(|error| {
        if objects == 0 {
            return failed("DeleteBucket")(error);
        }
        call_error(error, |error| {
            format!(
                "S3 DeleteBucket failed after {objects} objects were deleted: {} - {}",
                error.name, error.message
            )
        })
    })?;
    Ok(row("deleted", objects, ""))
}

fn delete_bucket() -> TableFunctionSet {
    on_bucket(
        "s3_delete_bucket",
        "deleting S3 buckets",
        || {
            vec![
                ("cascade".into(), BOOLEAN),
                ("region".into(), VARCHAR),
                ("secret".into(), VARCHAR),
                ("dry_run".into(), BOOLEAN),
            ]
        },
        || {
            vec![
                ("status", VARCHAR),
                ("name", VARCHAR),
                ("region", VARCHAR),
                ("deleted_objects", BIGINT),
                ("warning", VARCHAR),
            ]
        },
        |given| {
            let bucket = given.bucket()?;
            let cascade = given.flag("cascade")? == Some(true);
            let dry_run = given.flag("dry_run")? == Some(true);
            Ok(Action(Box::new(move || delete(&bucket, cascade, dry_run))))
        },
    )
}

pub(super) fn functions() -> Vec<TableFunctionSet> {
    vec![
        super::single(list_buckets()),
        super::single(create_bucket()),
        get_bucket(),
        bucket_tags(),
        update_bucket(),
        delete_bucket(),
    ]
}
