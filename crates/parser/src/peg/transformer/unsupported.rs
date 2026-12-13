//! DuckDB 2.0 statements and clauses the grammar accepts but roastedDuck's parse tree or
//! engine cannot represent yet: their transforms raise a `Not implemented` error naming the
//! feature, so such SQL fails cleanly after parsing rather than as a syntax error. The
//! features belong to later milestones of the 2.0 port (see `docs/v2.0-parser-port.md`).
//!
//! Also the 2.0.1 forms that map onto the existing parse tree: `JOIN BY (TYPE name)`
//! (`TransformJoinByClause`) and `SHOW [ALL] EXTERNAL RESOURCES` / `SHOW EXTERNAL RESOURCE
//! TYPES` (`transform_external_resource.cpp`, queries over table functions).

use crate::build;

use super::prelude::*;

/// A `Not implemented` error for the feature `what`.
fn not_supported_yet(what: &str) -> Error {
    Error::not_implemented(format!("{what} is not supported yet"))
}

/// `SELECT * FROM function(arguments)`.
fn select_star_from_table_function(function: &str, arguments: Vec<ParsedExpression>) -> QueryNode {
    let mut select_node = build::select_node();
    select_node.select_list.push(build::star());
    *select_node.from_table = build::table_ref(TableRefKind::TableFunction(TableFunctionRef {
        function: Box::new(build::function(function, arguments)),
        column_name_alias: Vec::new(),
        with_ordinality: OrdinalityType::WithoutOrdinality,
    }));
    build::query_node(QueryNodeKind::Select(Box::new(select_node)))
}

impl PegTransformer {
    /// `TransformDropConstraint`: `ALTER TABLE ... DROP CONSTRAINT` (not supported by DuckDB
    /// either).
    pub(super) fn transform_drop_constraint(&mut self, _parse_result: &ParseResult) -> Result<AlterInfo> {
        Err(Error::not_implemented("No support for that ALTER TABLE option yet!"))
    }

    /// `CREATE TRIGGER` (triggers: milestone M3).
    pub(super) fn transform_create_trigger_stmt(&mut self, _parse_result: &ParseResult) -> Result<CreateInfo> {
        Err(not_supported_yet("CREATE TRIGGER"))
    }

    /// `DROP TRIGGER` (triggers: milestone M3).
    pub(super) fn transform_drop_trigger(&mut self, _parse_result: &ParseResult) -> Result<DropInfo> {
        Err(not_supported_yet("DROP TRIGGER"))
    }

    /// `CREATE/REGISTER/DESTROY EXTERNAL RESOURCE`, `ATTACH TO` / `CONNECT TO` an external
    /// resource (external resources: milestone M3).
    pub(super) fn transform_external_resource_statement(
        &mut self,
        _parse_result: &ParseResult,
    ) -> Result<SqlStatement> {
        Err(not_supported_yet("External resources"))
    }

    /// `CREATE/DROP EXTENSION REPOSITORY` (extension repositories: milestone M3).
    pub(super) fn transform_extension_repository_statement(
        &mut self,
        _parse_result: &ParseResult,
    ) -> Result<SqlStatement> {
        Err(not_supported_yet("Extension repositories"))
    }

    /// `CONNECT [target]` (sessions: milestone M3).
    pub(super) fn transform_connect_statement(&mut self, _parse_result: &ParseResult) -> Result<SqlStatement> {
        Err(not_supported_yet("CONNECT"))
    }

    /// `DISCONNECT` (sessions: milestone M3).
    pub(super) fn transform_disconnect_statement(&mut self, _parse_result: &ParseResult) -> Result<SqlStatement> {
        Err(not_supported_yet("DISCONNECT"))
    }

    /// `... JOIN ... [APPROX | EXACT] NEAREST [k] BY ...` (nearest joins: milestone M3).
    pub(super) fn transform_nearest_join(&mut self, _parse_result: &ParseResult) -> Result<TableRef> {
        Err(not_supported_yet("NEAREST joins"))
    }

    /// `TransformJoinByClause`: `JOIN BY (TYPE name) ref ON/USING ...`, a join of the named
    /// `JoinType` (an optional `_join` suffix is ignored).
    pub(super) fn transform_join_by_clause(&mut self, parse_result: &ParseResult) -> Result<TableRef> {
        let list = parse_result.list()?;
        // Parens('TYPE' ColLabel)
        let col_label: String = self.transform_child(list.child(2)?.parens_content()?.list()?, 1)?;
        let mut type_name = col_label.as_str();
        if type_name.len() >= 5 && type_name[type_name.len() - 5..].eq_ignore_ascii_case("_join") {
            type_name = &type_name[..type_name.len() - 5];
        }
        let join_type = JoinType::ALL
            .into_iter()
            .find(|join_type| join_type.name().eq_ignore_ascii_case(type_name))
            .ok_or_else(|| {
                let names: Vec<&str> = JoinType::ALL.iter().map(|join_type| join_type.name()).collect();
                crate::candidates::enum_error(type_name, "JoinType", &names)
            })?;
        if join_type == JoinType::Invalid {
            return Err(Error::parser(format!("\"{col_label}\" is not a valid join type for JOIN BY")));
        }
        let right: TableRef = self.transform_child(list, 3)?;
        let mut result = JoinRef {
            left: Box::new(build::empty_table_ref()),
            right: Box::new(right),
            condition: None,
            join_type,
            ref_type: JoinRefType::Regular,
            using_columns: Vec::new(),
            delim_flipped: false,
            duplicate_eliminated_columns: Vec::new(),
            is_implicit: false,
        };
        let qualifier: JoinQualifier = self.transform_child(list, 4)?;
        if let Some(on_clause) = qualifier.on_clause {
            result.condition = Some(Box::new(on_clause));
        } else if !qualifier.using_columns.is_empty() {
            result.using_columns = qualifier.using_columns;
        } else {
            return Err(Error::internal("Invalid join qualifier found."));
        }
        Ok(build::table_ref(TableRefKind::Join(Box::new(result))))
    }

    /// `TransformShowExternalResourceTypes`: `SHOW EXTERNAL RESOURCE TYPES` is `SELECT * FROM
    /// duckdb_external_resource_types()`.
    pub(super) fn transform_show_external_resource_types(
        &mut self,
        _parse_result: &ParseResult,
    ) -> Result<QueryNode> {
        Ok(select_star_from_table_function("duckdb_external_resource_types", Vec::new()))
    }

    /// `TransformShowExternalResources`: `SHOW [ALL] EXTERNAL RESOURCES [WITH TYPE type]` is
    /// `SELECT * FROM duckdb_external_resources([discover := true] [, type := type])`.
    pub(super) fn transform_show_external_resources(&mut self, parse_result: &ParseResult) -> Result<QueryNode> {
        let list = parse_result.list()?;
        let mut arguments = Vec::new();
        if list.has(1)? {
            let mut discover = ParsedExpression::constant(Value::boolean(true));
            discover.alias = "discover".into();
            arguments.push(discover);
        }
        if let Some(resource_type) = list.optional(4)? {
            // ShowExternalResourcesType <- 'WITH' 'TYPE' ExternalResourceType
            let resource_type = resource_type.list()?.list(2)?.choice(0)?;
            let resource_type: String = match &resource_type.kind {
                ParseResultKind::String { text, .. } => text.clone(),
                _ => super::names::name_text(resource_type).or_else(|_| self.transform(resource_type))?,
            };
            let mut type_argument = build::varchar_constant(&resource_type);
            type_argument.alias = "type".into();
            arguments.push(type_argument);
        }
        Ok(select_star_from_table_function("duckdb_external_resources", arguments))
    }
}
