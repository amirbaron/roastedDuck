//! Redshift: its clusters, its serverless workgroups, and passwords for both.

use serde_json::{Value, json};

use super::{Access, Call, CallError, Client, Protocol, Service, error_codes, port, xml};

const CLUSTERS: Service = Service {
    signing_name: "redshift",
    host_label: "redshift",
    id: "Redshift",
    api_version: "2012-12-01",
    protocol: Protocol::Xml,
    errors: error_codes::REDSHIFT,
};

const SERVERLESS: Service = Service {
    signing_name: "redshift-serverless",
    host_label: "redshift-serverless",
    id: "Redshift Serverless",
    api_version: "2021-04-21",
    protocol: Protocol::Json,
    errors: error_codes::REDSHIFT_SERVERLESS,
};

/// A text here and below is empty if the answer leaves it out.
#[derive(Debug)]
pub struct Cluster {
    pub identifier: String,
    /// Empty while the cluster is not available.
    pub address: String,
    pub port: i32,
    pub database: String,
    pub status: String,
    pub namespace_arn: String,
}

/// A user and its password for a short time.
pub struct DbCredentials {
    pub user: String,
    pub password: String,
}

impl std::fmt::Debug for DbCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DbCredentials").finish_non_exhaustive()
    }
}

#[derive(Debug)]
pub struct Redshift(Client);

impl Redshift {
    pub fn new(access: &Access, region: &str) -> Self {
        Self(Client::new(access, region))
    }

    /// The first cluster that `found` takes, of all or of those with an identifier.
    pub fn find_cluster(
        &self,
        identifier: Option<&str>,
        found: impl Fn(&Cluster) -> bool,
    ) -> Result<Option<Cluster>, CallError> {
        let mut marker = String::new();
        loop {
            let mut parameters = Vec::new();
            if let Some(identifier) = identifier {
                parameters.push(("ClusterIdentifier".to_owned(), identifier));
            }
            if !marker.is_empty() {
                parameters.push(("Marker".to_owned(), marker.as_str()));
            }
            let page = self.0.send_query(&CLUSTERS, "DescribeClusters", &parameters)?;
            let cluster = page.items("Clusters", "Cluster").map(cluster).find(&found);
            let next = page.text("Marker").to_owned();
            if cluster.is_some() || next.is_empty() || identifier.is_some() {
                return Ok(cluster);
            }
            marker = next;
        }
    }

    /// A password for the caller's own identity.
    pub fn cluster_credentials(
        &self,
        identifier: &str,
        database: &str,
        seconds: i32,
    ) -> Result<DbCredentials, CallError> {
        let seconds_text = seconds.to_string();
        let mut parameters = Vec::new();
        if !database.is_empty() {
            parameters.push(("DbName".to_owned(), database));
        }
        parameters.push(("ClusterIdentifier".to_owned(), identifier));
        if seconds > 0 {
            parameters.push(("DurationSeconds".to_owned(), &seconds_text));
        }
        let result = self
            .0
            .send_query(&CLUSTERS, "GetClusterCredentialsWithIAM", &parameters)?;
        Ok(DbCredentials {
            user: result.text("DbUser").to_owned(),
            password: result.text("DbPassword").to_owned(),
        })
    }
}

fn cluster(cluster: &xml::Element) -> Cluster {
    let none = xml::Element::default();
    let endpoint = cluster.child("Endpoint").unwrap_or(&none);
    Cluster {
        identifier: cluster.text("ClusterIdentifier").to_owned(),
        address: endpoint.text("Address").to_owned(),
        port: port(endpoint.text("Port")),
        database: cluster.text("DBName").to_owned(),
        status: cluster.text("ClusterStatus").to_owned(),
        namespace_arn: cluster.text("ClusterNamespaceArn").to_owned(),
    }
}

/// The database and the users of a serverless warehouse.
#[derive(Debug)]
pub struct ServerlessNamespace {
    pub id: String,
    pub arn: String,
    pub name: String,
    pub database: String,
}

/// The compute of a serverless warehouse.
#[derive(Debug)]
pub struct Workgroup {
    pub id: String,
    pub arn: String,
    pub name: String,
    pub namespace: String,
    pub address: String,
    pub port: i32,
}

#[derive(Debug)]
pub struct RedshiftServerless(Client);

impl RedshiftServerless {
    pub fn new(access: &Access, region: &str) -> Self {
        Self(Client::new(access, region))
    }

    fn call(&self, action: &str, input: &Value) -> Result<Value, CallError> {
        let endpoint = self
            .0
            .access
            .configuration
            .endpoint(&SERVERLESS, &self.0.region)?;
        self.0.send_json(
            &SERVERLESS,
            &Call {
                method: "POST",
                endpoint: &endpoint,
                path: "/",
                query: "",
                content_type: "application/x-amz-json-1.1",
                target: Some(format!("RedshiftServerless.{action}")),
                body: input.to_string().into_bytes(),
                checksum: false,
            },
        )
    }

    /// The first item of a paged list that `found` takes.
    fn find<T>(
        &self,
        action: &str,
        items: &str,
        read: fn(&Value) -> T,
        found: impl Fn(&T) -> bool,
    ) -> Result<Option<T>, CallError> {
        let mut input = json!({});
        loop {
            let page = self.call(action, &input)?;
            let item = page[items]
                .as_array()
                .into_iter()
                .flatten()
                .map(read)
                .find(&found);
            let next = text(&page["nextToken"]);
            if item.is_some() || next.is_empty() {
                return Ok(item);
            }
            input = json!({ "nextToken": next });
        }
    }

    pub fn find_namespace(
        &self,
        found: impl Fn(&ServerlessNamespace) -> bool,
    ) -> Result<Option<ServerlessNamespace>, CallError> {
        self.find("ListNamespaces", "namespaces", namespace, found)
    }

    pub fn find_workgroup(&self, found: impl Fn(&Workgroup) -> bool) -> Result<Option<Workgroup>, CallError> {
        self.find("ListWorkgroups", "workgroups", workgroup, found)
    }

    pub fn namespace(&self, name: &str) -> Result<ServerlessNamespace, CallError> {
        let answer = self.call("GetNamespace", &json!({ "namespaceName": name }))?;
        Ok(namespace(&answer["namespace"]))
    }

    /// A password for the caller's own identity.
    pub fn credentials(
        &self,
        workgroup: &str,
        database: &str,
        seconds: i32,
    ) -> Result<DbCredentials, CallError> {
        let mut input = json!({});
        if !database.is_empty() {
            input["dbName"] = database.into();
        }
        if seconds > 0 {
            input["durationSeconds"] = seconds.into();
        }
        input["workgroupName"] = workgroup.into();
        let answer = self.call("GetCredentials", &input)?;
        Ok(DbCredentials {
            user: text(&answer["dbUser"]),
            password: text(&answer["dbPassword"]),
        })
    }
}

fn namespace(item: &Value) -> ServerlessNamespace {
    ServerlessNamespace {
        id: text(&item["namespaceId"]),
        arn: text(&item["namespaceArn"]),
        name: text(&item["namespaceName"]),
        database: text(&item["dbName"]),
    }
}

fn workgroup(item: &Value) -> Workgroup {
    let endpoint = &item["endpoint"];
    Workgroup {
        id: text(&item["workgroupId"]),
        arn: text(&item["workgroupArn"]),
        name: text(&item["workgroupName"]),
        namespace: text(&item["namespaceName"]),
        address: text(&endpoint["address"]),
        port: endpoint["port"]
            .as_i64()
            .and_then(|port| i32::try_from(port).ok())
            .unwrap_or_default(),
    }
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}
