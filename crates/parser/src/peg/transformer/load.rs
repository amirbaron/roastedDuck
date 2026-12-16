//! The transform functions of DuckDB's `transform_load.cpp`: `LOAD`, `[FORCE] INSTALL`
//! and `UPDATE EXTENSIONS`.

use super::prelude::*;

impl PegTransformer {
    /// `TransformLoadStatement`: `LOAD ColIdOrString FromSource? ExtensionAlias?`.
    pub(super) fn transform_load_statement(&mut self, parse_result: &ParseResult) -> Result<SqlStatement> {
        let list = parse_result.list()?;
        let filename = self.transform_child(list, 1)?;
        let mut info = empty_load_info(filename, LoadType::Load);
        if let Some(from_source) = list.optional(2)? {
            let repository_info: ExtensionRepositoryInfo = self.transform(from_source)?;
            info.repository = repository_info.name.into();
            info.repo_is_alias = repository_info.repository_is_alias;
        }
        if list.has(3)? {
            // `LOAD ... AS alias` (`LoadType::LOAD_AS`): loading an extension under another name.
            return Err(Error::not_implemented("LOAD ... AS is not supported yet"));
        }
        Ok(SqlStatement::new(SqlStatementKind::Load(info)))
    }

    /// `TransformInstallStatement`: `FORCE? INSTALL IdentifierOrStringLiteral FromSource?
    /// VersionNumber?`.
    pub(super) fn transform_install_statement(&mut self, parse_result: &ParseResult) -> Result<SqlStatement> {
        let list = parse_result.list()?;
        let load_type = if list.has(0)? {
            LoadType::ForceInstall
        } else {
            LoadType::Install
        };
        // 'FORCE'? 'INSTALL' InstallAndLoad? IdentifierOrStringLiteral FromSource? VersionNumber?
        let extension_name: QualifiedName = self.transform_child(list, 3)?;
        let mut info = empty_load_info(extension_name.name, load_type);
        info.load_after_install = list.has(2)?;
        if let Some(from_source) = list.optional(4)? {
            let repository_info: ExtensionRepositoryInfo = self.transform(from_source)?;
            info.repository = repository_info.name.into();
            info.repo_is_alias = repository_info.repository_is_alias;
        }
        if let Some(version) = self.transform_optional(list, 5)? {
            info.version = version;
        }
        Ok(SqlStatement::new(SqlStatementKind::Load(info)))
    }

    /// `TransformFromSource`: `FROM (Identifier / StringLiteral)`; an identifier is a
    /// repository alias.
    pub(super) fn transform_from_source(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<ExtensionRepositoryInfo> {
        let name_result = parse_result.list()?.child(1)?;
        if parse_result.name == "FromSourceString" {
            return Ok(ExtensionRepositoryInfo {
                name: self.transform(name_result)?,
                repository_is_alias: false,
            });
        }
        Ok(ExtensionRepositoryInfo {
            name: super::names::name_text(name_result)?,
            repository_is_alias: true,
        })
    }

    /// `TransformUpdateExtensionsStatement`: `UPDATE EXTENSIONS
    /// Parens(List(Identifier))?`.
    pub(super) fn transform_update_extensions_statement(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<SqlStatement> {
        let mut info = UpdateExtensionsInfo {
            extensions_to_update: Vec::new(),
        };
        if let Some(extensions) = parse_result.list()?.optional(2)? {
            for extension in extensions.parens_content()?.list_elements()? {
                info.extensions_to_update
                    .push(extension.identifier()?.to_owned().into());
            }
        }
        Ok(SqlStatement::new(SqlStatementKind::UpdateExtensions(info)))
    }

    /// `ExtensionRepositoryStatement`: `CREATE [OR REPLACE] EXTENSION REPOSITORY [IF NOT EXISTS]
    /// name [WITH PREFIX 'prefix' [USING PUBLIC KEY[S] 'key', ...]]` and `DROP EXTENSION
    /// REPOSITORY [IF EXISTS] name`, as a `LoadStatement` (`TransformCreateExtensionRepositoryStmt`,
    /// `TransformCreateExtensionRepositoryFromHostStmt`, `TransformDropExtensionRepositoryStmt`).
    pub(super) fn transform_extension_repository_statement(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<SqlStatement> {
        let statement = parse_result.list()?.choice(0)?;
        let list = statement.list()?;
        if statement.name == "DropExtensionRepositoryStmt" {
            // 'DROP' 'EXTENSION' 'REPOSITORY' IfExists? ExtensionRepositoryName
            let mut info = empty_load_info(ByteString::new(), LoadType::DropRepository);
            info.repository = super::names::name_text(list.child(4)?)?.into();
            info.missing_ok = list.has(3)?;
            return Ok(SqlStatement::new(SqlStatementKind::Load(info)));
        }
        // 'CREATE' OrReplace? 'EXTENSION' 'REPOSITORY' IfNotExists? ExtensionRepositoryName
        //     (RepositoryPrefix RepositoryPublicKey?)?
        let mut info = empty_load_info(ByteString::new(), LoadType::CreateRepository);
        info.repository = super::names::name_text(list.child(5)?)?.into();
        if statement.name == "CreateExtensionRepositoryStmt" {
            // RepositoryPrefix <- 'WITH'? 'PREFIX' StringLiteral (`TransformRepositoryPrefix`): an
            // empty prefix is not "no prefix", which resolves the repository from its host.
            let prefix: String = self.transform_child(list.child(6)?.list()?, 2)?;
            if prefix.is_empty() {
                return Err(Error::parser(
                    "CREATE EXTENSION REPOSITORY: the prefix cannot be empty. Leave WITH PREFIX out to resolve \
                     the repository from its host",
                ));
            }
            info.repository_url = prefix;
            // RepositoryPublicKey <- 'USING'? 'PUBLIC' ('KEYS' / 'KEY') List(StringLiteral)
            if let Some(keys) = list.optional(7)? {
                for key in keys.list()?.child(3)?.list_elements()? {
                    info.public_keys.push(self.transform(key)?);
                }
            }
        }
        let or_replace = list.has(1)?;
        let if_not_exists = list.has(4)?;
        if or_replace && if_not_exists {
            return Err(Error::parser("Cannot combine OR REPLACE with IF NOT EXISTS"));
        }
        if or_replace {
            info.on_conflict = OnCreateConflict::ReplaceOnConflict;
        } else if if_not_exists {
            info.on_conflict = OnCreateConflict::IgnoreOnConflict;
        }
        Ok(SqlStatement::new(SqlStatementKind::Load(info)))
    }

    /// `TransformVersionNumber`: `VERSION IdentifierOrStringLiteral`.
    pub(super) fn transform_version_number(&mut self, parse_result: &ParseResult) -> Result<ByteString> {
        let version: QualifiedName = self.transform_child(parse_result.list()?, 1)?;
        Ok(version.name)
    }
}

/// A `LoadInfo` of `load_type` for `filename`, every other field at its default.
fn empty_load_info(filename: ByteString, load_type: LoadType) -> LoadInfo {
    LoadInfo {
        filename,
        load_type,
        repository: ByteString::new(),
        version: ByteString::new(),
        repo_is_alias: false,
        alias: ByteString::new(),
        repository_url: String::new(),
        public_keys: Vec::new(),
        on_conflict: OnCreateConflict::ErrorOnConflict,
        missing_ok: false,
        load_after_install: false,
    }
}
