//! S3's buckets: their life and their settings. Objects are read and written elsewhere.

use std::fmt::Write as _;

use super::{
    Access, ApiError, Call, CallError, Client, HttpResponse, Protocol, Service, Timestamp, endpoint,
    error_codes, escape, xml,
};

pub(super) const SERVICE: Service = Service {
    signing_name: "s3",
    host_label: "s3",
    id: "S3",
    api_version: "2006-03-01",
    protocol: Protocol::Xml,
    errors: error_codes::S3,
};

#[derive(Debug)]
pub struct Bucket {
    pub name: Option<String>,
    pub region: Option<String>,
    pub created_at: Option<Timestamp>,
}

#[derive(Debug)]
pub struct BucketPage {
    pub buckets: Vec<Bucket>,
    /// Empty on the last page.
    pub continuation_token: String,
}

/// One version of an object, or the mark that it is deleted.
#[derive(Debug)]
pub struct ObjectVersion {
    pub key: String,
    pub version: String,
}

/// Where a listing of versions goes on.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct VersionMarker {
    pub key: String,
    pub version: String,
}

#[derive(Debug)]
pub struct VersionPage {
    pub versions: Vec<ObjectVersion>,
    /// `None` on the last page.
    pub next: Option<VersionMarker>,
}

/// An object that could not be deleted.
#[derive(Debug)]
pub struct DeleteFailure {
    pub key: String,
    pub code: String,
    pub message: String,
}

/// The tables in which S3 describes a bucket's objects. A text is empty if the answer leaves it out.
#[derive(Debug)]
pub struct MetadataConfiguration {
    pub table_bucket_arn: String,
    pub namespace: String,
    pub journal: MetadataTable,
    pub inventory: MetadataTable,
}

#[derive(Debug)]
pub struct MetadataTable {
    pub status: String,
    pub arn: String,
}

/// The most entries in a page of versions and in one request to delete.
pub const BATCH_SIZE: usize = 1000;

#[derive(Debug)]
pub struct S3(Client);

impl S3 {
    pub fn new(access: &Access, region: &str) -> Self {
        Self(Client::new(access, region))
    }

    fn call(
        &self,
        method: &'static str,
        bucket: &str,
        query: &str,
        body: Vec<u8>,
        checksum: bool,
    ) -> Result<(xml::Element, HttpResponse), CallError> {
        let endpoint = self.0.access.configuration.endpoint(&SERVICE, &self.0.region)?;
        let (endpoint, path) = if bucket.is_empty() {
            (endpoint, "/".to_owned())
        } else {
            endpoint::of_bucket(&endpoint, bucket)?
        };
        self.0.send_xml(
            &SERVICE,
            &Call {
                method,
                endpoint: &endpoint,
                path: &path,
                query,
                content_type: "application/xml",
                target: None,
                body,
                checksum,
            },
        )
    }

    fn get(&self, bucket: &str, query: &str) -> Result<xml::Element, CallError> {
        self.call("GET", bucket, query, Vec::new(), false)
            .map(|(document, _)| document)
    }

    fn put(&self, bucket: &str, query: &str, body: xml::Writer) -> Result<(), CallError> {
        self.call("PUT", bucket, query, body.finish(), true).map(drop)
    }

    fn delete(&self, bucket: &str, query: &str) -> Result<(), CallError> {
        self.call("DELETE", bucket, query, Vec::new(), false).map(drop)
    }

    /// The account's buckets, of all regions if none is given.
    pub fn list_buckets(&self, region: Option<&str>, token: &str) -> Result<BucketPage, CallError> {
        let mut query = String::new();
        if let Some(region) = region {
            query = format!("bucket-region={}&", escape(region));
        }
        if !token.is_empty() {
            let _ = write!(query, "continuation-token={}&", escape(token));
        }
        let _ = write!(query, "max-buckets={BATCH_SIZE}");
        let page = self.get("", &query)?;
        Ok(BucketPage {
            buckets: page
                .items("Buckets", "Bucket")
                .map(|bucket| Bucket {
                    name: bucket.optional_text("Name").map(str::to_owned),
                    region: bucket.optional_text("BucketRegion").map(str::to_owned),
                    created_at: bucket.optional_text("CreationDate").map(Timestamp::parse),
                })
                .collect(),
            continuation_token: page.text("ContinuationToken").to_owned(),
        })
    }

    /// Asks whether a bucket is there. The answer, also a refusal, names the bucket's region in
    /// the header [`BUCKET_REGION`].
    pub fn head_bucket(&self, bucket: &str) -> Result<Option<String>, CallError> {
        let (_, response) = self.call("HEAD", bucket, "", Vec::new(), false)?;
        Ok(response.header(BUCKET_REGION).map(str::to_owned))
    }

    pub fn create_bucket(&self, bucket: &str) -> Result<(), CallError> {
        let region = self.0.region.as_str();
        // The first region is the one a bucket goes to if the request names none, and must.
        let body = if region == "us-east-1" {
            Vec::new()
        } else {
            let mut configuration = xml::Writer::new("CreateBucketConfiguration");
            configuration.text("LocationConstraint", region);
            configuration.finish()
        };
        self.call("PUT", bucket, "", body, false).map(drop)
    }

    pub fn delete_bucket(&self, bucket: &str) -> Result<(), CallError> {
        self.delete(bucket, "")
    }

    /// The tags in the order of the answer; `None` if the bucket has no set of tags.
    pub fn tags(&self, bucket: &str) -> Result<Option<Vec<(String, String)>>, CallError> {
        Ok(
            existing(self.get(bucket, "tagging"), "NoSuchTagSet")?.map(|document| {
                document
                    .items("TagSet", "Tag")
                    .map(|tag| (tag.text("Key").to_owned(), tag.text("Value").to_owned()))
                    .collect()
            }),
        )
    }

    /// Replaces all tags.
    pub fn put_tags<'a>(
        &self,
        bucket: &str,
        tags: impl Iterator<Item = (&'a str, &'a str)>,
    ) -> Result<(), CallError> {
        let mut body = xml::Writer::new("Tagging");
        body.element("TagSet", |set| {
            for (key, value) in tags {
                set.element("Tag", |tag| {
                    tag.text("Key", key);
                    tag.text("Value", value);
                });
            }
        });
        self.put(bucket, "tagging", body)
    }

    pub fn delete_tags(&self, bucket: &str) -> Result<(), CallError> {
        self.delete(bucket, "tagging")
    }

    /// `Enabled` or `Suspended`; `None` if the bucket never kept versions.
    pub fn versioning(&self, bucket: &str) -> Result<Option<String>, CallError> {
        let document = self.get(bucket, "versioning")?;
        let status = document.text("Status").trim();
        Ok((!status.is_empty()).then(|| status.to_owned()))
    }

    pub fn put_versioning(&self, bucket: &str, enabled: bool) -> Result<(), CallError> {
        let mut body = xml::Writer::new("VersioningConfiguration");
        body.text("Status", if enabled { "Enabled" } else { "Suspended" });
        self.put(bucket, "versioning", body)
    }

    /// Whether all public access is blocked; `None` if the bucket does not say.
    pub fn blocks_public_access(&self, bucket: &str) -> Result<Option<bool>, CallError> {
        let answer = self.get(bucket, "publicAccessBlock");
        Ok(existing(answer, "NoSuchPublicAccessBlockConfiguration")?
            .map(|document| PUBLIC_ACCESS_BLOCKS.iter().all(|block| document.flag(block))))
    }

    pub fn put_public_access_block(&self, bucket: &str, blocked: bool) -> Result<(), CallError> {
        let mut body = xml::Writer::new("PublicAccessBlockConfiguration");
        for block in PUBLIC_ACCESS_BLOCKS {
            body.text(block, if blocked { "true" } else { "false" });
        }
        self.put(bucket, "publicAccessBlock", body)
    }

    /// A page of all versions of all objects. An object of a bucket without versions has the
    /// version `null`.
    pub fn list_versions(&self, bucket: &str, after: &VersionMarker) -> Result<VersionPage, CallError> {
        let mut query = String::new();
        if !after.key.is_empty() {
            query = format!("key-marker={}&", escape(&after.key));
        }
        let _ = write!(query, "max-keys={BATCH_SIZE}");
        if !after.version.is_empty() {
            let _ = write!(query, "&version-id-marker={}", escape(&after.version));
        }
        query += "&versions=versions";
        let page = self.get(bucket, &query)?;
        Ok(VersionPage {
            versions: page
                .all("Version")
                .chain(page.all("DeleteMarker"))
                .map(|version| ObjectVersion {
                    key: version.text("Key").to_owned(),
                    version: version.text("VersionId").to_owned(),
                })
                .collect(),
            next: page.flag("IsTruncated").then(|| VersionMarker {
                key: page.text("NextKeyMarker").to_owned(),
                version: page.text("NextVersionIdMarker").to_owned(),
            }),
        })
    }

    /// Deletes at most [`BATCH_SIZE`] versions and returns those it could not delete.
    pub fn delete_versions(
        &self,
        bucket: &str,
        versions: &[ObjectVersion],
    ) -> Result<Vec<DeleteFailure>, CallError> {
        let mut body = xml::Writer::new("Delete");
        for version in versions {
            body.element("Object", |object| {
                object.text("Key", &version.key);
                object.text("VersionId", &version.version);
            });
        }
        body.text("Quiet", "true");
        let (document, _) = self.call("POST", bucket, "delete", body.finish(), true)?;
        Ok(document
            .all("Error")
            .map(|error| DeleteFailure {
                key: error.text("Key").to_owned(),
                code: error.text("Code").to_owned(),
                message: error.text("Message").to_owned(),
            })
            .collect())
    }

    /// `None` if the bucket has no such configuration.
    pub fn metadata_configuration(&self, bucket: &str) -> Result<Option<MetadataConfiguration>, CallError> {
        let answer = existing(self.get(bucket, "metadataConfiguration"), NO_METADATA)?;
        Ok(answer.map(|document| {
            let result = document
                .child("MetadataConfigurationResult")
                .cloned()
                .unwrap_or_default();
            let text =
                |part: &str, name: &str| result.child(part).map_or("", |part| part.text(name)).to_owned();
            let table = |part: &str| MetadataTable {
                status: text(part, "TableStatus"),
                arn: text(part, "TableArn"),
            };
            MetadataConfiguration {
                table_bucket_arn: text("DestinationResult", "TableBucketArn"),
                namespace: text("DestinationResult", "TableNamespace"),
                journal: table("JournalTableConfigurationResult"),
                inventory: table("InventoryTableConfigurationResult"),
            }
        }))
    }

    /// Has S3 describe the bucket's objects in tables. The records of changes stay forever if no
    /// number of days is given.
    pub fn create_metadata_configuration(
        &self,
        bucket: &str,
        inventory: bool,
        journal_days: Option<i32>,
    ) -> Result<(), CallError> {
        let mut body = xml::Writer::new("MetadataConfiguration");
        body.element("JournalTableConfiguration", |journal| {
            journal.element("RecordExpiration", |expiration| {
                if let Some(days) = journal_days {
                    expiration.text("Expiration", "ENABLED");
                    expiration.text("Days", &days.to_string());
                } else {
                    expiration.text("Expiration", "DISABLED");
                }
            });
        });
        if inventory {
            body.element("InventoryTableConfiguration", |inventory| {
                inventory.text("ConfigurationState", "ENABLED");
            });
        }
        self.call("POST", bucket, "metadataConfiguration", body.finish(), true)
            .map(drop)
    }

    /// Deletes the configuration and its tables. False if there was none.
    pub fn delete_metadata_configuration(&self, bucket: &str) -> Result<bool, CallError> {
        Ok(existing(self.delete(bucket, "metadataConfiguration"), NO_METADATA)?.is_some())
    }
}

/// The header with the region of a bucket.
pub const BUCKET_REGION: &str = "x-amz-bucket-region";

const NO_METADATA: &str = "MetadataConfigurationNotFound";

const PUBLIC_ACCESS_BLOCKS: [&str; 4] = [
    "BlockPublicAcls",
    "IgnorePublicAcls",
    "BlockPublicPolicy",
    "RestrictPublicBuckets",
];

/// Takes the error that a setting does not exist for the answer it is.
fn existing<T>(answer: Result<T, CallError>, missing: &str) -> Result<Option<T>, CallError> {
    match answer {
        Ok(answer) => Ok(Some(answer)),
        Err(CallError::Failed(ApiError { name, .. })) if name == missing => Ok(None),
        Err(error) => Err(error),
    }
}
