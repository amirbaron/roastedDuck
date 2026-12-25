//! RDS: how to reach a database instance.

use super::{Access, CallError, Client, Protocol, Service, error_codes, port, xml};

const SERVICE: Service = Service {
    signing_name: "rds",
    host_label: "rds",
    id: "RDS",
    api_version: "2014-10-31",
    protocol: Protocol::Xml,
    errors: error_codes::RDS,
};

/// A text is empty if the answer leaves it out.
#[derive(Debug)]
pub struct DbInstance {
    /// Empty while the instance is not available.
    pub address: String,
    pub port: i32,
    pub engine: String,
    pub engine_version: String,
    pub database: String,
    pub master_user: String,
    pub status: String,
    pub iam_authentication: bool,
}

/// The instance with an identifier, which is unique in an account and a region.
pub fn describe_db_instance(
    access: &Access,
    region: &str,
    identifier: &str,
) -> Result<Option<DbInstance>, CallError> {
    let result = Client::new(access, region).send_query(
        &SERVICE,
        "DescribeDBInstances",
        &[("DBInstanceIdentifier".to_owned(), identifier)],
    )?;
    let none = xml::Element::default();
    Ok(result.items("DBInstances", "DBInstance").next().map(|instance| {
        let endpoint = instance.child("Endpoint").unwrap_or(&none);
        DbInstance {
            address: endpoint.text("Address").to_owned(),
            port: port(endpoint.text("Port")),
            engine: instance.text("Engine").to_owned(),
            engine_version: instance.text("EngineVersion").to_owned(),
            database: instance.text("DBName").to_owned(),
            master_user: instance.text("MasterUsername").to_owned(),
            status: instance.text("DBInstanceStatus").to_owned(),
            iam_authentication: instance.flag("IAMDatabaseAuthenticationEnabled"),
        }
    }))
}
