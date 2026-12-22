//! `ATTACH` with a storage type of the `aws` extension, which hands the statement to another type.

use std::sync::Arc;

use roastedduck_ast::{AttachInfo, LoadType};
use roastedduck_common::Result;
use roastedduck_types::Value;

use super::{Connection, StaticExtension};
use crate::attached::{AttachOptions, AttachedDatabase};
use crate::aws::{ArnTarget, PublishedExtension, StorageType};

impl Connection {
    /// Attaches what `info` names by way of `storage`. `path` is the path without the prefix that
    /// told the type.
    pub(super) fn attach_with_aws(
        &mut self,
        storage: StorageType,
        info: &AttachInfo,
        path: &[u8],
        options: &AttachOptions,
    ) -> Result<Option<Arc<AttachedDatabase>>> {
        // Nothing is asked for a name that cannot be used.
        let databases = &self.database.instance.databases;
        let Some(name) = databases.new_remote_name(info, path, options)? else {
            return Ok(None);
        };
        let storage = match storage {
            StorageType::Arn => match crate::aws::arn_target(info)? {
                ArnTarget::Own(storage) => storage,
                ArnTarget::Iceberg(info) => return self.attach_as(info, "iceberg"),
            },
            storage => storage,
        };
        if let StorageType::Published(extension) = storage {
            let path = String::from_utf8_lossy(info.path.as_bytes());
            self.load_published_extension(extension, &path)?;
            // Only an extension for DuckDB's C++ interface could have a storage type.
            return Err(extension.without_storage(&path));
        }
        let transaction = self.transactions.current();
        let context = self.client_context(transaction);
        let database = self.database.clone();
        let mut attach = crate::aws::postgres_attach(storage, &context, info, || {
            database
                .load_extension(StaticExtension::Postgres.name())
                .map(drop)
        })?;
        attach.info.name = name;
        self.attach_as(attach.info.clone(), StaticExtension::Postgres.name())
            .map_err(|error| attach.error(error))
    }

    /// Runs the statement with another type.
    fn attach_as(&mut self, mut info: AttachInfo, db_type: &str) -> Result<Option<Arc<AttachedDatabase>>> {
        info.options.insert("type".into(), Value::varchar(db_type));
        self.attach_database_inner(&info)
    }

    /// `HostExtension::Load`
    fn load_published_extension(&mut self, extension: PublishedExtension, path: &str) -> Result<()> {
        extension.require_own_repository(path, &self.repository_settings())?;
        let config =
            crate::extensions::ExtensionConfig::from_settings(|name| self.current_setting(name).ok());
        if !config.is_installed_from(PublishedExtension::HOST, extension.name())? {
            return Err(extension.not_installed(path));
        }
        let mut load = crate::extensions::named_load(extension.name().as_bytes(), LoadType::Load);
        load.repository = PublishedExtension::HOST.into();
        self.run_load(&load)
    }
}
