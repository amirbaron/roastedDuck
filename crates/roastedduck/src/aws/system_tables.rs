//! The functions on system tables: Iceberg tables in which the services of AWS describe what an
//! account has, in table buckets that AWS manages.

use std::sync::Arc;

use roastedduck_common::{Error, ErrorKind, Result};
use roastedduck_function::{
    TableFunction, TableFunctionBindInput, TableFunctionReplacement, TableFunctionSet,
};
use roastedduck_types::{LogicalType, Value};

use super::arguments::{Named, null_text};
use super::{secret, sql};
use crate::action_function::{Action, Rows, action_function};
use crate::external_resources::sql_literal;

const VARCHAR: LogicalType = LogicalType::VARCHAR;

/// The tables of the regions, a region or a list of them as SQL.
fn list(regions: &str, secret: &str) -> Result<Rows> {
    const NAME: &str = "aws_system_tables";
    let comma = if regions.is_empty() { "" } else { ", " };
    let buckets = sql::run(
        NAME,
        &format!(
            "SELECT region, arn, name, error FROM s3tables_table_buckets({regions}{}) WHERE error IS NOT NULL OR type = 'aws' ORDER BY region, name",
            sql::secret_argument(secret, comma)
        ),
    )?;
    let mut rows = Rows::new();
    for bucket in buckets {
        let [region, arn, name, error] = <[Value; 4]>::try_from(bucket)
            .map_err(|_| Error::internal("a table bucket without its four columns"))?;
        if !error.is_null() {
            rows.push(failed_row(
                &[region, null_text(), null_text(), null_text()],
                error,
            ));
            continue;
        }
        let service = name.to_varchar()?;
        let service = Value::varchar(service.strip_prefix("aws-").unwrap_or_default());
        let tables = sql::run(
            NAME,
            &format!(
                "SELECT namespace, name, table_arn, type, managed_by_service, created_at, modified_at FROM s3tables_tables({}{}) ORDER BY namespace, name",
                sql_literal(&arn),
                sql::secret_argument(secret, ", ")
            ),
        );
        let bucket = [region, name, arn, service];
        match tables {
            Ok(tables) => rows.extend(tables.into_iter().map(|table| {
                let mut row = bucket.to_vec();
                row.extend(table);
                row.push(null_text());
                row
            })),
            Err(error) if error.kind() == ErrorKind::Interrupt => return Err(error),
            // A bucket that cannot be read does not hide the others.
            Err(error) => rows.push(failed_row(&bucket, Value::varchar(error.raw_message()))),
        }
    }
    Ok(rows)
}

fn failed_row(bucket: &[Value; 4], error: Value) -> Vec<Value> {
    let mut row = bucket.to_vec();
    row.extend(std::iter::repeat_n(null_text(), 7));
    row.push(error);
    row
}

fn system_tables() -> TableFunction {
    let columns = || {
        [
            "region",
            "bucket",
            "bucket_arn",
            "service",
            "namespace",
            "name",
            "table_arn",
            "type",
            "managed_by_service",
            "created_at",
            "modified_at",
            "error",
        ]
        .map(|name| (name, VARCHAR))
        .to_vec()
    };
    let mut function = action_function("aws_system_tables", Vec::new(), columns, |input| {
        let named = Named(input);
        let given = |name| named.given(name).filter(|value| !value.is_null());
        let regions = match (given("region"), given("regions")) {
            (Some(_), Some(_)) => {
                return Err(Error::invalid_input(
                    "aws_system_tables: pass either region := or regions :=, not both",
                ));
            }
            (region, regions) => region.or(regions).map(sql_literal).unwrap_or_default(),
        };
        let secret = named.text("secret")?;
        Ok(Action(Box::new(move || list(&regions, &secret))))
    });
    function.named_parameters = vec![
        ("region".into(), VARCHAR),
        ("regions".into(), LogicalType::list(VARCHAR)),
        ("secret".into(), VARCHAR),
    ];
    function
}

/// Replaces the call by a scan of the table's Iceberg metadata.
fn scan(input: &TableFunctionBindInput<'_>) -> Result<Option<TableFunctionReplacement>> {
    const NAME: &str = "aws_system_table";
    if input.inputs.iter().any(Value::is_null) {
        return Err(Error::invalid_input(format!(
            "{NAME}: bucket, namespace and name must not be NULL"
        )));
    }
    let [bucket, namespace, table] = [0, 1, 2].map(|index| input.inputs[index].to_varchar());
    let (bucket, namespace, table) = (bucket?, namespace?, table?);
    let named = Named(input);
    let secret = sql::secret_argument(&named.text("secret")?, ", ");
    let arn = if bucket.starts_with("arn:") {
        bucket
    } else {
        let region = secret::region(&named.text("region")?, "")?;
        if region.is_empty() {
            return Err(Error::invalid_input(format!(
                "{NAME}: no region for bucket '{bucket}': pass region := '<region>' or set s3_region, AWS_REGION or the profile's region"
            )));
        }
        let query = format!(
            "SELECT arn FROM s3tables_table_buckets({}{secret}) WHERE name = {}",
            sql::literal(&region),
            sql::literal(&bucket)
        );
        sql::first_value(sql::run(NAME, &query)?)
            .ok_or_else(|| {
                Error::invalid_input(format!("{NAME}: no table bucket '{bucket}' in region '{region}'"))
            })?
            .to_varchar()?
    };
    let query = format!(
        "SELECT metadata_location FROM s3tables_table_metadata_location({}, {}, {}{secret})",
        sql::literal(&arn),
        sql::literal(&namespace),
        sql::literal(&table)
    );
    let location = sql::first_value(sql::run(NAME, &query)?).filter(|location| !location.is_null());
    let location = location.ok_or_else(|| {
        Error::new(
            ErrorKind::Io,
            format!(
                "{NAME}: '{namespace}.{table}' in {arn} has no metadata yet (the table is still being created)"
            ),
        )
    })?;
    Ok(Some(TableFunctionReplacement {
        query: format!("SELECT * FROM iceberg_scan({})", sql_literal(&location)).into(),
        error: String::new(),
    }))
}

fn system_table() -> TableFunction {
    let mut function = TableFunction::new("aws_system_table", vec![VARCHAR; 3]);
    function.bind_replace = Some(Arc::new(scan));
    function.named_parameters = vec![("region".into(), VARCHAR), ("secret".into(), VARCHAR)];
    function
}

/// The known kinds of system tables: who writes them, where they are, the type of external
/// resource that they list, and the call that turns them on.
const FAMILIES: [[&str; 6]; 8] = [
    [
        "glue-catalog-export",
        "aws-catalog",
        "glue",
        "%",
        "aws.glue",
        "glue PutDataCatalogExportConfiguration",
    ],
    [
        "glue-catalog-export",
        "aws-catalog",
        "catalog_metadata",
        "%",
        "aws.glue",
        "glue PutDataCatalogExportConfiguration",
    ],
    [
        "s3-metadata",
        "aws-s3",
        "b\\_%",
        "journal",
        "aws.s3.bucket",
        "s3 CreateBucketMetadataConfiguration",
    ],
    [
        "s3-metadata",
        "aws-s3",
        "b\\_%",
        "inventory",
        "aws.s3.bucket",
        "s3 CreateBucketMetadataConfiguration",
    ],
    [
        "s3-metadata",
        "aws-s3",
        "b\\_%",
        "annotation",
        "aws.s3.bucket",
        "s3 CreateBucketMetadataConfiguration",
    ],
    [
        "athena-system-tables",
        "aws-athena",
        "metadata",
        "%",
        "aws.athena",
        "athena CreateSystemTableConfiguration",
    ],
    [
        "redshift-system-tables",
        "aws-redshift",
        "%",
        "sys\\_%",
        "aws.redshift",
        "redshift EnableLogging s3table",
    ],
    [
        "cloudwatch-logs",
        "aws-cloudwatch",
        "logs",
        "%",
        "aws.cloudwatch",
        "observabilityadmin CreateS3TableIntegration",
    ],
];

fn system_table_families() -> TableFunction {
    let columns = || {
        [
            "family",
            "bucket",
            "namespace_pattern",
            "table_pattern",
            "resource_type",
            "enabled_by",
            "enable_function",
        ]
        .map(|name| (name, VARCHAR))
        .to_vec()
    };
    action_function("aws_system_table_families", Vec::new(), columns, |_| {
        Ok(Action(Box::new(|| {
            let row = |family: &[&str; 6]| {
                let mut row: Vec<_> = family.iter().map(Value::varchar).collect();
                row.push(null_text());
                row
            };
            Ok(FAMILIES.iter().map(row).collect())
        })))
    })
}

pub(super) fn functions() -> [TableFunctionSet; 3] {
    [system_tables(), system_table(), system_table_families()].map(super::single)
}
