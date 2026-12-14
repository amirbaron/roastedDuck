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

    /// `CREATE [OR REPLACE] [TEMPORARY] TRIGGER ...`: the parser's checks of the trigger
    /// (`TransformReferencingClause`) and of `TransformCreateStatement`, then not supported
    /// yet. `create` is the `CreateStatement` list, `trigger` its `CreateTriggerStmt`.
    pub(super) fn reject_create_trigger(&mut self, create: List<'_>, trigger: &ParseResult) -> Result<SqlStatement> {
        // 'TRIGGER' IfNotExists? TriggerName TriggerTiming TriggerEvent 'ON' BaseTableName
        // ReferencingClause? ForEachClause? TriggerBody
        let trigger_list = trigger.list()?;
        if let Some(referencing) = trigger_list.optional(7)? {
            // ReferencingClause <- 'REFERENCING' ReferencingItem ReferencingItem?
            let referencing = referencing.list()?;
            let mut new_table: Option<String> = None;
            let mut old_table: Option<String> = None;
            let items = [Some(referencing.child(1)?), referencing.optional(2)?];
            for item in items.into_iter().flatten() {
                // ReferencingItem <- ReferencingNewTableAs / ReferencingOldTableAs
                let alternative = item.list()?.choice(0)?;
                let name: String = self.transform_child(alternative.list()?, 3)?;
                let is_new = alternative.name == "ReferencingNewTableAs";
                let slot = if is_new { &mut new_table } else { &mut old_table };
                if slot.is_some() {
                    return Err(Error::parser(if is_new {
                        "NEW TABLE cannot be specified multiple times in REFERENCING clause"
                    } else {
                        "OLD TABLE cannot be specified multiple times in REFERENCING clause"
                    }));
                }
                *slot = Some(name);
            }
            if let (Some(new_table), Some(old_table)) = (&new_table, &old_table)
                && new_table.eq_ignore_ascii_case(old_table)
            {
                return Err(Error::parser("REFERENCING aliases must be distinct"));
            }
        }
        if create.has(1)? && trigger_list.has(1)? {
            return Err(Error::parser(
                "Cannot specify both OR REPLACE and IF NOT EXISTS within single create statement",
            ));
        }
        let persistent_type: Option<SecretPersistType> = self.transform_optional(create, 2)?;
        match persistent_type {
            Some(SecretPersistType::Persistent) => {
                Err(Error::parser("PERSISTENT is only supported for CREATE SECRET"))
            }
            Some(SecretPersistType::Temporary) => Err(Error::parser("Temporary triggers are not supported")),
            _ => Err(not_supported_yet("CREATE TRIGGER")),
        }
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

    /// `CREATE/DROP EXTENSION REPOSITORY` (extension repositories: milestone M3), after the
    /// check of `TransformRepositoryPrefix`.
    pub(super) fn transform_extension_repository_statement(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<SqlStatement> {
        let statement = parse_result.list()?.choice(0)?;
        if statement.name == "CreateExtensionRepositoryStmt" {
            // 'CREATE' OrReplace? 'EXTENSION' 'REPOSITORY' IfNotExists? Name RepositoryPrefix ...
            // RepositoryPrefix <- 'WITH'? 'PREFIX' StringLiteral
            let prefix: String = self.transform_child(statement.list()?.child(6)?.list()?, 2)?;
            if prefix.is_empty() {
                return Err(Error::parser(
                    "CREATE EXTENSION REPOSITORY: the prefix cannot be empty. Leave WITH PREFIX out to resolve \
                     the repository from its host",
                ));
            }
        }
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

    /// `... JOIN ... [APPROX | EXACT] NEAREST [k] BY ...` (nearest joins: milestone M3): the
    /// checks of `BuildNearestJoin`, then not supported yet.
    pub(super) fn transform_nearest_join(&mut self, parse_result: &ParseResult) -> Result<TableRef> {
        // `[JoinType] 'JOIN' ref [ApproxOrExact] 'NEAREST' [NumberLiteral] 'BY' ...`
        let list = parse_result.list()?;
        let join_type: JoinType = self.transform_optional(list, 0)?.unwrap_or(JoinType::Inner);
        if join_type != JoinType::Inner && join_type != JoinType::Left {
            return Err(Error::parser(format!(
                "NEAREST BY only supports INNER and LEFT OUTER joins, not {}",
                join_type.name()
            )));
        }
        if let Some(number) = self.transform_optional::<ParsedExpression>(list, 5)?
            && let ParsedExpressionKind::Constant(constant) = &number.kind
        {
            // `Literal::TryGetInt64`: only an integer counts
            let count = if constant.value()?.logical_type().is_integral() {
                constant.value()?.to_varchar()?.parse::<i64>().unwrap_or(0)
            } else {
                0
            };
            if count < 1 {
                return Err(Error::parser(format!(
                    "NEAREST expects a positive integer literal, got \"{}\"",
                    constant.value()?.to_varchar()?
                )));
            }
        }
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
            ranking_expression: None,
            nearest_count: 1,
            nearest_order_type: OrderType::Ascending,
            nearest_approx: false,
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
