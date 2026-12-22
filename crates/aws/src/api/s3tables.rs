//! S3 Tables: buckets of Iceberg tables.

use serde_json::{Map, Value, json};

use super::{
    Access, Call, CallError, Client, Protocol, Service, Timestamp, error_codes, escape, escape_segment,
};

pub(super) const SERVICE: Service = Service {
    signing_name: "s3tables",
    host_label: "s3tables",
    id: "S3Tables",
    api_version: "2018-05-10",
    protocol: Protocol::Json,
    errors: error_codes::S3_TABLES,
};

/// A text here and below is empty if the answer leaves it out.
#[derive(Debug)]
pub struct TableBucket {
    pub arn: String,
    pub name: String,
    pub owner_account_id: String,
    pub id: String,
    /// `customer`, or `aws` for a bucket that a service of AWS fills.
    pub kind: String,
    pub created_at: Timestamp,
}

#[derive(Debug)]
pub struct Namespace {
    pub name: String,
    pub id: String,
    pub created_at: Timestamp,
    pub created_by: String,
    pub owner_account_id: String,
}

#[derive(Debug)]
pub struct Table {
    pub namespace: String,
    pub namespace_id: String,
    pub name: String,
    pub kind: String,
    pub arn: String,
    pub created_at: Timestamp,
    pub modified_at: Timestamp,
    pub managed_by_service: String,
}

#[derive(Debug)]
pub struct MetadataLocation {
    pub metadata_location: String,
    pub warehouse_location: String,
    pub version_token: String,
}

#[derive(Debug)]
pub struct S3Tables(Client);

impl S3Tables {
    pub fn new(access: &Access, region: &str) -> Self {
        Self(Client::new(access, region))
    }

    fn call(&self, method: &'static str, path: &str, query: &str, body: Vec<u8>) -> Result<Value, CallError> {
        let endpoint = self.0.access.configuration.endpoint(&SERVICE, &self.0.region)?;
        self.0.send_json(
            &SERVICE,
            &Call {
                method,
                endpoint: &endpoint,
                path,
                query,
                content_type: "application/json",
                target: None,
                body,
                checksum: false,
            },
        )
    }

    fn get(&self, path: &str) -> Result<Value, CallError> {
        self.call("GET", path, "", Vec::new())
    }

    fn delete(&self, path: &str) -> Result<(), CallError> {
        self.call("DELETE", path, "", Vec::new()).map(drop)
    }

    /// Reads all pages of the list `items`.
    fn list<T>(
        &self,
        path: &str,
        filter: Option<(&str, &str)>,
        items: &str,
        read: fn(&Value) -> T,
    ) -> Result<Vec<T>, CallError> {
        let mut rows = Vec::new();
        let mut token = String::new();
        loop {
            let mut query = Vec::new();
            if !token.is_empty() {
                query.push(format!("continuationToken={}", escape(&token)));
            }
            if let Some((name, value)) = filter {
                query.push(format!("{name}={}", escape(value)));
            }
            let page = self.call("GET", path, &query.join("&"), Vec::new())?;
            rows.extend(page[items].as_array().into_iter().flatten().map(read));
            token = text(&page, "continuationToken");
            if token.is_empty() {
                return Ok(rows);
            }
        }
    }

    /// Creates a table bucket and returns its ARN.
    pub fn create_table_bucket<'a>(
        &self,
        name: &str,
        tags: impl Iterator<Item = (&'a str, &'a str)>,
    ) -> Result<String, CallError> {
        let tags: Map<String, Value> = tags
            .map(|(key, value)| (key.to_owned(), Value::from(value)))
            .collect();
        let body = json!({ "name": name, "tags": tags }).to_string();
        let answer = self.call("PUT", "/buckets", "", body.into_bytes())?;
        Ok(text(&answer, "arn"))
    }

    pub fn list_table_buckets(&self) -> Result<Vec<TableBucket>, CallError> {
        self.list("/buckets", None, "tableBuckets", table_bucket)
    }

    pub fn table_bucket(&self, arn: &str) -> Result<TableBucket, CallError> {
        self.get(&bucket_path(arn)).map(|answer| table_bucket(&answer))
    }

    pub fn delete_table_bucket(&self, arn: &str) -> Result<(), CallError> {
        self.delete(&bucket_path(arn))
    }

    /// The tags in the order of their keys.
    pub fn tags(&self, arn: &str) -> Result<Vec<(String, String)>, CallError> {
        let answer = self.get(&format!("/tag/{}", escape_segment(arn)))?;
        let mut tags: Vec<_> = answer["tags"]
            .as_object()
            .into_iter()
            .flatten()
            .map(|(key, value)| (key.clone(), value.as_str().unwrap_or_default().to_owned()))
            .collect();
        tags.sort();
        Ok(tags)
    }

    /// The policy of the bucket itself; the service answers with an error if there is none.
    pub fn bucket_policy(&self, arn: &str) -> Result<String, CallError> {
        self.get(&policy_path(arn))
            .map(|answer| text(&answer, "resourcePolicy"))
    }

    pub fn put_bucket_policy(&self, arn: &str, policy: &str) -> Result<(), CallError> {
        let body = json!({ "resourcePolicy": policy }).to_string();
        self.call("PUT", &policy_path(arn), "", body.into_bytes())
            .map(drop)
    }

    pub fn delete_bucket_policy(&self, arn: &str) -> Result<(), CallError> {
        self.delete(&policy_path(arn))
    }

    pub fn list_namespaces(&self, bucket_arn: &str) -> Result<Vec<Namespace>, CallError> {
        let path = format!("/namespaces/{}", escape_segment(bucket_arn));
        self.list(&path, None, "namespaces", |item| Namespace {
            name: namespace_name(item),
            id: text(item, "namespaceId"),
            created_at: time(item, "createdAt"),
            created_by: text(item, "createdBy"),
            owner_account_id: text(item, "ownerAccountId"),
        })
    }

    pub fn delete_namespace(&self, bucket_arn: &str, namespace: &str) -> Result<(), CallError> {
        self.delete(&format!(
            "/namespaces/{}/{}",
            escape_segment(bucket_arn),
            escape_segment(namespace)
        ))
    }

    pub fn list_tables(&self, bucket_arn: &str, namespace: &str) -> Result<Vec<Table>, CallError> {
        let path = format!("/tables/{}", escape_segment(bucket_arn));
        self.list(&path, Some(("namespace", namespace)), "tables", |item| Table {
            namespace: namespace_name(item),
            namespace_id: text(item, "namespaceId"),
            name: text(item, "name"),
            kind: text(item, "type"),
            arn: text(item, "tableARN"),
            created_at: time(item, "createdAt"),
            modified_at: time(item, "modifiedAt"),
            managed_by_service: text(item, "managedByService"),
        })
    }

    pub fn delete_table(&self, bucket_arn: &str, namespace: &str, table: &str) -> Result<(), CallError> {
        self.delete(&table_path(bucket_arn, namespace, table))
    }

    pub fn metadata_location(
        &self,
        bucket_arn: &str,
        namespace: &str,
        table: &str,
    ) -> Result<MetadataLocation, CallError> {
        let path = table_path(bucket_arn, namespace, table) + "/metadata-location";
        let answer = self.get(&path)?;
        Ok(MetadataLocation {
            metadata_location: text(&answer, "metadataLocation"),
            warehouse_location: text(&answer, "warehouseLocation"),
            version_token: text(&answer, "versionToken"),
        })
    }
}

fn bucket_path(arn: &str) -> String {
    format!("/buckets/{}", escape_segment(arn))
}

fn policy_path(arn: &str) -> String {
    bucket_path(arn) + "/policy"
}

fn table_path(bucket_arn: &str, namespace: &str, table: &str) -> String {
    format!(
        "/tables/{}/{}/{}",
        escape_segment(bucket_arn),
        escape_segment(namespace),
        escape_segment(table)
    )
}

fn table_bucket(item: &Value) -> TableBucket {
    TableBucket {
        arn: text(item, "arn"),
        name: text(item, "name"),
        owner_account_id: text(item, "ownerAccountId"),
        id: text(item, "tableBucketId"),
        kind: text(item, "type"),
        created_at: time(item, "createdAt"),
    }
}

/// The service speaks of a list of names, of which there is one today.
fn namespace_name(item: &Value) -> String {
    let parts: Vec<_> = item["namespace"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    parts.join(".")
}

fn text(object: &Value, key: &str) -> String {
    object[key].as_str().unwrap_or_default().to_owned()
}

fn time(object: &Value, key: &str) -> Timestamp {
    Timestamp::parse(object[key].as_str().unwrap_or_default())
}
