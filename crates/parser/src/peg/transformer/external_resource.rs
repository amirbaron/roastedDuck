//! The transform functions of DuckDB 2.0.1's `transform_external_resource.cpp` and
//! `transform_external_resource_source.cpp`: `CREATE/REGISTER/DESTROY EXTERNAL RESOURCE` and
//! `ATTACH TO [NEW TEMPORARY] EXTERNAL RESOURCE`.

use crate::hash_order::CiHashMap;

use super::prelude::*;

fn connect(
    name: ByteString,
    name_is_string_literal: bool,
    target_is_local: bool,
    external_resource: Option<Box<ExternalResourceOptions>>,
    options: Vec<GenericCopyOption>,
) -> Result<SqlStatement> {
    let (parsed_options, literals) = super::attach::split_generic_options(options, "CONNECT")?;
    let mut options = OrderedMap::default();
    for (key, value) in literals.iter() {
        let key = key
            .to_str()
            .map_err(|_| Error::parser("Invalid CONNECT option name"))?;
        options.insert(key.to_owned(), value.clone());
    }
    let info = ConnectInfo {
        name,
        name_is_string_literal,
        target_is_local,
        options,
        external_resource,
    };
    Ok(SqlStatement::new(SqlStatementKind::Connect(Box::new(
        ConnectStatement { info, parsed_options },
    ))))
}

impl PegTransformer {
    pub(super) fn transform_connect_statement(&mut self, result: &ParseResult) -> Result<SqlStatement> {
        let Some(target) = result.list()?.optional(1)? else {
            return connect(ByteString::new(), false, false, None, Vec::new());
        };
        let target = target.list()?.choice(0)?;
        match target.name {
            "LocalSessionTarget" => connect(ByteString::new(), false, true, None, Vec::new()),
            "StringSessionTarget" => {
                let list = target.list()?;
                let name = list.child(0)?.string_literal()?.0.into();
                let options = self.transform_optional(list, 1)?.unwrap_or_default();
                connect(name, true, false, None, options)
            }
            "CatalogSessionTarget" => {
                let name = super::names::name_text(target.list()?.child(0)?)?;
                connect(name.into(), false, false, None, Vec::new())
            }
            _ => Err(Error::internal("Unknown CONNECT target")),
        }
    }

    pub(super) fn transform_disconnect_statement(&mut self, _result: &ParseResult) -> Result<SqlStatement> {
        Ok(SqlStatement::new(SqlStatementKind::Disconnect))
    }

    /// `ExternalResourceStatement <- CreateExternalResourceStmt / RegisterExternalResourceStmt /
    /// DestroyExternalResourceStmt / AttachToExternalResource / ConnectToExternalResource`.
    pub(super) fn transform_external_resource_statement(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<SqlStatement> {
        let statement = parse_result.list()?.choice(0)?;
        match statement.name {
            "CreateExternalResourceStmt" => self.transform_create_external_resource(statement),
            "RegisterExternalResourceStmt" => self.transform_register_external_resource(statement),
            "DestroyExternalResourceStmt" => self.transform_destroy_external_resource(statement),
            "AttachToExternalResource" => self.transform_attach_to_external_resource(statement),
            "ConnectToExternalResource" => {
                let list = statement.list()?;
                let resource = self.transform_external_resource_source(list.child(2)?)?;
                let options = if let Some(opts) = list.optional(3)? {
                    self.transform_child(opts.list()?, 0)?
                } else {
                    Vec::new()
                };
                connect(ByteString::new(), false, false, Some(Box::new(resource)), options)
            }
            _ => Err(Error::internal("Unknown external resource statement")),
        }
    }

    /// `ExternalResourceType <- StringLiteral / ExternalResourceTypeName`: a type in quotes is
    /// taken as written; one spelled bare (a dotted name or a plain word) is folded to lowercase,
    /// as types are registered in lowercase (`TransformExternalResourceTypeName`).
    pub(super) fn transform_external_resource_type(&mut self, parse_result: &ParseResult) -> Result<String> {
        let choice = parse_result.list()?.choice(0)?;
        if let ParseResultKind::String { text, .. } = &choice.kind {
            return Ok(text.to_string());
        }
        let name = super::names::name_text(choice).or_else(|_| self.transform::<String>(choice))?;
        Ok(name.to_ascii_lowercase())
    }

    /// `CreateExternalResourceStmt <- 'CREATE' ExternalResourceKeyword ExternalResourceType
    /// AttachAlias? ExternalResourceCreationOptions?`.
    fn transform_create_external_resource(&mut self, parse_result: &ParseResult) -> Result<SqlStatement> {
        let list = parse_result.list()?;
        let type_name = self.transform_external_resource_type(list.child(2)?)?;
        let name: Option<String> = self.transform_optional(list, 3)?;
        let options = match list.optional(4)? {
            Some(options) => {
                let options: Vec<GenericCopyOption> = self.transform_child(options.list()?, 0)?;
                collect_generic_options(options, "EXTERNAL RESOURCE")?
            }
            None => CaseInsensitiveMap::default(),
        };
        Ok(SqlStatement::new(SqlStatementKind::ExternalResource(Box::new(
            ExternalResourceStatement {
                operation: ExternalResourceOperation::Create,
                type_name,
                name: name.unwrap_or_default().into(),
                options,
                handle: None,
            },
        ))))
    }

    /// `RegisterExternalResourceStmt <- 'REGISTER' ExternalResourceKeyword ExternalResourceType
    /// AttachAlias? 'FROM' Expression`.
    fn transform_register_external_resource(&mut self, parse_result: &ParseResult) -> Result<SqlStatement> {
        let list = parse_result.list()?;
        let type_name = self.transform_external_resource_type(list.child(2)?)?;
        let name: Option<String> = self.transform_optional(list, 3)?;
        let handle: ParsedExpression = self.transform_child(list, 5)?;
        Ok(SqlStatement::new(SqlStatementKind::ExternalResource(Box::new(
            ExternalResourceStatement {
                operation: ExternalResourceOperation::Register,
                type_name,
                name: name.unwrap_or_default().into(),
                options: CaseInsensitiveMap::default(),
                handle: Some(Box::new(handle)),
            },
        ))))
    }

    /// `DestroyExternalResourceStmt <- 'DESTROY' ExternalResourceKeyword ColId`.
    fn transform_destroy_external_resource(&mut self, parse_result: &ParseResult) -> Result<SqlStatement> {
        let list = parse_result.list()?;
        let col_id = list.child(2)?;
        let name = super::names::name_text(col_id).or_else(|_| self.transform::<String>(col_id))?;
        Ok(SqlStatement::new(SqlStatementKind::ExternalResource(Box::new(
            ExternalResourceStatement {
                operation: ExternalResourceOperation::Destroy,
                type_name: String::new(),
                name: name.into(),
                options: CaseInsensitiveMap::default(),
                handle: None,
            },
        ))))
    }

    /// `ExternalResourceSource <- ExternalResourceCreateClause / ExternalResourceReferenceClause`:
    /// `NEW TEMPORARY EXTERNAL RESOURCE <type> [(create opts)]` provisions a fresh resource
    /// (`TransformExternalResourceCreateClause`); `EXTERNAL RESOURCE <name>` borrows a registered one
    /// (`TransformExternalResourceReferenceClause`).
    fn transform_external_resource_source(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<ExternalResourceOptions> {
        let clause = parse_result.list()?.choice(0)?;
        let list = clause.list()?;
        let mut result = ExternalResourceOptions::default();
        if clause.name == "ExternalResourceCreateClause" {
            // 'NEW' 'TEMPORARY' ExternalResourceKeyword ExternalResourceType ExternalResourceCreationOptions?
            result.provider = self.transform_external_resource_type(list.child(3)?)?;
            if let Some(options) = list.optional(4)? {
                let options: Vec<GenericCopyOption> = self.transform_child(options.list()?, 0)?;
                result.parsed_params = collect_generic_options(options, "EXTERNAL RESOURCE")?;
            }
        } else {
            // ExternalResourceKeyword ColId
            let col_id = list.child(1)?;
            result.reference_name =
                super::names::name_text(col_id).or_else(|_| self.transform::<String>(col_id))?;
        }
        Ok(result)
    }

    /// `AttachToExternalResource <- 'ATTACH' 'TO' ExternalResourceSource AttachAlias AttachOptions?`:
    /// an `ATTACH` carrying the external resource (`TransformAttachToExternalResource`).
    fn transform_attach_to_external_resource(&mut self, parse_result: &ParseResult) -> Result<SqlStatement> {
        let list = parse_result.list()?;
        let external_resource = self.transform_external_resource_source(list.child(2)?)?;
        // The alias is mandatory in the grammar: it separates the create params from the attach
        // options.
        let name: String = self.transform_child(list, 3)?;
        let mut info = AttachInfo {
            name: name.into(),
            path: ByteString::new(),
            options: OrderedMap::default(),
            on_conflict: OnCreateConflict::ErrorOnConflict,
            parsed_options: CaseInsensitiveMap::default(),
            parsed_path: None,
            external_resource: Some(Box::new(external_resource)),
        };
        if let Some(options) = list.optional(4)? {
            let options: Vec<GenericCopyOption> = self.transform_child(options.list()?, 0)?;
            let (parsed_options, values) = super::attach::split_generic_options(options, "ATTACH")?;
            info.parsed_options = parsed_options;
            info.options = values;
        }
        Ok(SqlStatement::new(SqlStatementKind::Attach(Box::new(info))))
    }
}

/// The options as parsed expressions, a bare flag as `true` (DuckDB 2.0.1's
/// `CollectGenericOptions`), in the iteration order of DuckDB's `case_insensitive_map_t`.
fn collect_generic_options(
    options: Vec<GenericCopyOption>,
    statement_name: &str,
) -> Result<CaseInsensitiveMap<ParsedExpression, ByteString>> {
    let mut result = CiHashMap::new();
    for option in options {
        if let Some(expression) = option.expression {
            result.set(option.name, expression);
            continue;
        }
        let value = match <[Value; 1]>::try_from(option.children) {
            Ok([value]) => {
                if value.is_null() {
                    return Err(Error::binder(format!(
                        "NULL is not supported as a valid option for {statement_name} option \"{}\"",
                        option.name
                    )));
                }
                value
            }
            // Bare flag (e.g. `(SPOT)`) binds to boolean true, as in SplitGenericOptions.
            Err(children) if children.is_empty() => Value::boolean(true),
            Err(_) => {
                return Err(Error::parser(format!(
                    "Option \"{}\" can only have one argument",
                    option.name
                )));
            }
        };
        result.set(option.name, ParsedExpression::constant(value));
    }
    Ok(result
        .into_ordered()
        .into_iter()
        .map(|(key, value)| (ByteString::from(key), value))
        .collect())
}
