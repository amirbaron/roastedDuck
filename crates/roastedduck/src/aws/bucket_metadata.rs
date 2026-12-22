//! The functions on the tables in which S3 describes the objects of a bucket.

use roastedduck_aws::api::s3::{MetadataConfiguration, S3};
use roastedduck_aws::api::{Access, CallError};
use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_function::{TableFunction, TableFunctionBindInput, TableFunctionSet};
use roastedduck_types::{LogicalType, Value};

use super::arguments::{Named, optional};
use super::client::{self, call_error};
use super::{identity, secret};
use crate::action_function::{Action, Rows, action_function};

const VARCHAR: LogicalType = LogicalType::VARCHAR;

/// The bucket of a call. The requests go to its region, which these functions do not look up.
struct Bucket {
    name: String,
    region: String,
    secret: String,
}

fn failed(call: &'static str) -> impl FnOnce(CallError) -> Error {
    move |error| {
        call_error(error, |error| {
            format!("S3 {call} failed: {} - {}", error.name, error.message)
        })
    }
}

impl Bucket {
    fn read(function: &str, input: &TableFunctionBindInput<'_>) -> Result<Self> {
        let name = optional_text(&input.inputs[0])?;
        if name.is_empty() {
            return Err(Error::invalid_input(format!(
                "{function}: the bucket must not be NULL or empty"
            )));
        }
        let named = Named(input);
        let region = secret::region(&named.text("region")?, "")?;
        if region.is_empty() {
            return Err(Error::invalid_input(format!(
                "{function}: no region for bucket '{name}': pass region := '<region>' or set s3_region, AWS_REGION or the profile's region"
            )));
        }
        Ok(Self {
            name,
            region,
            secret: named.text("secret")?,
        })
    }

    fn s3(&self) -> Result<S3> {
        let context = client::context()?;
        let credentials = identity::credentials(&identity::find(&context, &self.secret)?, "S3")?;
        let access: Access = client::access(&context, credentials)?;
        Ok(S3::new(&access, &self.region))
    }

    /// A row with the configuration if the bucket has one.
    fn configuration(&self, s3: &S3) -> Result<Rows> {
        let configuration = s3
            .metadata_configuration(&self.name)
            .map_err(failed("GetBucketMetadataConfiguration"))?;
        Ok(configuration
            .iter()
            .map(|configuration| self.row(configuration))
            .collect())
    }

    fn row(&self, configuration: &MetadataConfiguration) -> Vec<Value> {
        let MetadataConfiguration {
            table_bucket_arn,
            namespace,
            journal,
            inventory,
        } = configuration;
        let mut row = vec![Value::varchar(&self.name), Value::varchar(&self.region)];
        row.extend(
            [
                table_bucket_arn,
                namespace,
                &journal.status,
                &journal.arn,
                &inventory.status,
                &inventory.arn,
            ]
            .map(|text| optional(text)),
        );
        row
    }
}

fn optional_text(value: &Value) -> Result<String> {
    if value.is_null() {
        return Ok(String::new());
    }
    value.to_varchar()
}

fn configuration_columns() -> Vec<(&'static str, LogicalType)> {
    [
        "bucket",
        "region",
        "table_bucket_arn",
        "namespace",
        "journal_status",
        "journal_table_arn",
        "inventory_status",
        "inventory_table_arn",
    ]
    .map(|name| (name, VARCHAR))
    .to_vec()
}

fn region_and_secret() -> Vec<(String, LogicalType)> {
    vec![("region".into(), VARCHAR), ("secret".into(), VARCHAR)]
}

fn get_configuration() -> TableFunction {
    const NAME: &str = "s3_bucket_metadata_configuration";
    let mut function = action_function(NAME, vec![VARCHAR], configuration_columns, |input| {
        let bucket = Bucket::read(NAME, input)?;
        Ok(Action(Box::new(move || bucket.configuration(&bucket.s3()?))))
    });
    function.named_parameters = region_and_secret();
    function
}

fn create_configuration() -> TableFunction {
    const NAME: &str = "s3_create_bucket_metadata_configuration";
    let mut function = action_function(NAME, vec![VARCHAR], configuration_columns, |input| {
        let bucket = Bucket::read(NAME, input)?;
        let named = Named(input);
        let inventory = named.flag("inventory") != Some(false);
        let days = named.integer("journal_expiration_days").unwrap_or_default();
        if days < 0 {
            return Err(Error::invalid_input(format!(
                "{NAME}: journal_expiration_days must be >= 0"
            )));
        }
        let days = i32::try_from(days).map_err(|_| {
            Error::invalid_input(format!("{NAME}: journal_expiration_days must be <= {}", i32::MAX))
        })?;
        Ok(Action(Box::new(move || {
            let s3 = bucket.s3()?;
            s3.create_metadata_configuration(&bucket.name, inventory, (days > 0).then_some(days))
                .map_err(failed("CreateBucketMetadataConfiguration"))?;
            let rows = bucket.configuration(&s3)?;
            if rows.is_empty() {
                return Err(Error::new(
                    ErrorKind::Io,
                    format!(
                        "{NAME}: the configuration of bucket '{}' was created but cannot be read back",
                        bucket.name
                    ),
                ));
            }
            Ok(rows)
        })))
    });
    function.named_parameters = region_and_secret();
    function.named_parameters.extend([
        ("inventory".into(), LogicalType::BOOLEAN),
        ("journal_expiration_days".into(), LogicalType::BIGINT),
    ]);
    function
}

fn delete_configuration() -> TableFunction {
    const NAME: &str = "s3_delete_bucket_metadata_configuration";
    let mut function = action_function(
        NAME,
        vec![VARCHAR],
        || vec![("status", VARCHAR)],
        |input| {
            let bucket = Bucket::read(NAME, input)?;
            Ok(Action(Box::new(move || {
                let existed = bucket
                    .s3()?
                    .delete_metadata_configuration(&bucket.name)
                    .map_err(failed("DeleteBucketMetadataConfiguration"))?;
                Ok(vec![vec![Value::varchar(if existed {
                    "deleted"
                } else {
                    "absent"
                })]])
            })))
        },
    );
    function.named_parameters = region_and_secret();
    function
}

pub(super) fn functions() -> [TableFunctionSet; 3] {
    [
        get_configuration(),
        create_configuration(),
        delete_configuration(),
    ]
    .map(super::single)
}
