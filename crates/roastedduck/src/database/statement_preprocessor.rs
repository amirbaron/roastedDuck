//! `StatementPreprocessor`: the statements a pragma or a multi-statement stands for.
use std::io::Read;

use roastedduck_ast::{SqlStatement, SqlStatementKind};
use roastedduck_common::{ByteString, Error, ErrorKind, Result};
use roastedduck_types::Value;

use crate::Connection;

fn import_io_error(path: &[u8], error: &std::io::Error) -> Error {
    roastedduck_storage::file_system::callback_error(error).unwrap_or_else(|| {
        Error::new_bytes(
            ErrorKind::Io,
            roastedduck_common::byte_format!(
                "Cannot open file \"{path}\": {}",
                roastedduck_common::os_error_text(error)
            ),
        )
    })
}

impl Connection {
    /// `StatementPreprocessor::PreprocessStatement`: the statements a pragma or a
    /// multi-statement stands for, which run as one query; any other statement as it is.
    pub(super) fn expand_statement(&mut self, statement: SqlStatement) -> Result<Vec<SqlStatement>> {
        if let SqlStatementKind::Set(set) = &statement.kind
            && set.from_pragma
        {
            let name = &set.name;
            self.log_warning(roastedduck_common::byte_format!(
                "Using \"PRAGMA {name}=...\" to set a setting is deprecated and will be removed in a future \
                 release, use \"SET {name}=...\" instead."
            ))?;
        }
        if !matches!(
            statement.kind,
            SqlStatementKind::Pragma(_) | SqlStatementKind::Multi(_)
        ) {
            return Ok(vec![statement]);
        }
        // Only these look at the catalog and need a transaction.
        if self.transactions.has_current() && self.transactions.is_invalidated() {
            return Err(crate::transaction::TransactionContext::aborted_error());
        }
        let require_new = self.transactions.is_auto_commit() && !self.transactions.has_current();
        self.transactions.current();
        let outcome = self.expand_in_transaction(statement);
        let invalidates = outcome
            .as_ref()
            .is_err_and(|error| super::invalidates_transaction(error.kind()));
        let ended = if require_new || !self.transactions.is_auto_commit() {
            self.end_client_statement(outcome.is_ok(), invalidates)
        } else {
            Ok(())
        };
        outcome.and_then(|statements| ended.map(|()| statements))
    }

    fn expand_in_transaction(&mut self, statement: SqlStatement) -> Result<Vec<SqlStatement>> {
        let statements = match statement.kind {
            SqlStatementKind::Multi(statements) => statements,
            SqlStatementKind::Pragma(ref pragma) => {
                let name = pragma.name.clone();
                let parameters = self.bind_pragma_parameters(statement.clone())?;
                if name.eq_ignore_ascii_case("import_database") {
                    self.import_database_statements(&parameters.parameters)?
                } else {
                    let instance = self.database.instance();
                    let query = if crate::fts::is_pragma(&name) {
                        let transaction = self.transactions.current();
                        let context = self.client_context(transaction);
                        let json_is_loaded = self.database.extension_is_loaded("json");
                        Some(crate::fts::pragma_query(
                            &context,
                            &name,
                            &parameters,
                            json_is_loaded,
                        )?)
                    } else if instance.has_extension_pragma(&name) {
                        Some(
                            instance
                                .extension_pragma_query(&name, &parameters.parameters)?
                                .into(),
                        )
                    } else if name.eq_ignore_ascii_case("enable_profiling")
                        || name.eq_ignore_ascii_case("enable_profile")
                    {
                        // `PragmaEnableProfilingStatement`: in the format used last.
                        let format = self.settings.profiler.print_format.name();
                        Some(roastedduck_common::byte_format!(
                            "SET enable_profiling='{format}'"
                        ))
                    } else {
                        crate::system_functions::pragma_query(&name, &parameters.parameters)?.map(Into::into)
                    };
                    let Some(query) = query else {
                        return Ok(vec![statement]);
                    };
                    roastedduck_parser::parse_bytes(query.as_ref())?
                }
            }
            _ => return Ok(vec![statement]),
        };
        // They run in the query's transaction, which a transaction statement would end or
        // take over.
        if statements.len() > 1
            && let Some(child) = statements
                .iter()
                .find(|child| matches!(child.kind, SqlStatementKind::Transaction(_)))
        {
            return Err(Error::invalid_input(roastedduck_common::byte_format!(
                "A statement that expands into several cannot contain a transaction statement: {}",
                child.query
            )));
        }
        Ok(statements)
    }

    /// Expand the actual export files through the current filesystem, retaining byte
    /// paths and rebasing each COPY to the supplied import directory.
    pub(super) fn import_database_statements(&self, parameters: &[Value]) -> Result<Vec<SqlStatement>> {
        let _scope = self.query_scope();
        let directory = parameters
            .first()
            .map(Value::to_varchar_bytes)
            .transpose()?
            .unwrap_or_default();
        let join = |name: &[u8]| -> ByteString {
            if directory.ends_with(b"/") {
                roastedduck_common::byte_format!("{directory}{name}")
            } else {
                roastedduck_common::byte_format!("{directory}/{name}")
            }
        };
        let mut statements = Vec::new();
        for name in ["schema.sql", "load.sql"] {
            let path = join(name.as_bytes());
            roastedduck_function::file_system::verify_can_access_file(&path)?;
            let filesystem = roastedduck_storage::file_system::DatabaseFileSystem::for_path(&path);
            let mut file = filesystem
                .open(
                    &path,
                    roastedduck_function::registered_files::OpenFlags {
                        read: true,
                        write: false,
                        create: false,
                        truncate: false,
                    },
                )
                .map_err(|error| import_io_error(&path, &error))?;
            let size = file.size().map_err(|error| import_io_error(&path, &error))?;
            let size =
                usize::try_from(size).map_err(|_| Error::invalid_input("Import SQL file is too large"))?;
            let mut query = vec![0; size];
            file.read_exact(&mut query)
                .map_err(|error| import_io_error(&path, &error))?;
            if name != "load.sql" {
                statements.extend(roastedduck_parser::parse_bytes_with_options(
                    &query,
                    &self.settings.parser_options(),
                )?);
                continue;
            }
            // `Parser::GetBuiltinParser`: the session's parser options do not apply.
            for mut statement in roastedduck_parser::parse_bytes(&query)? {
                let SqlStatementKind::Copy(copy) = &mut statement.kind else {
                    return Err(Error::invalid_input(roastedduck_common::byte_format!(
                        "IMPORT DATABASE: load.sql may only contain COPY statements, found: {}",
                        statement.query
                    )));
                };
                let basename = copy
                    .file_path
                    .rsplit(|byte| matches!(byte, b'/' | b'\\'))
                    .next()
                    .unwrap_or_default();
                copy.file_path = join(basename);
                statements.push(statement);
            }
        }
        Ok(statements)
    }
}
