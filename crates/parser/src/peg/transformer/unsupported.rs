//! DuckDB 2.0 statements and clauses of later milestones of the 2.0 port. Those the parse
//! tree has (NEAREST joins, triggers) are transformed into it and the binder raises the
//! `Not implemented` error; those whose statement classes are not ported yet (external
//! resources, extension repositories, `CONNECT`) raise it here, so such SQL fails cleanly
//! after parsing rather than as a syntax error (see `docs/v2.0-parse-tree-port.md`).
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
        Err(Error::not_implemented(
            "No support for that ALTER TABLE option yet!",
        ))
    }

    /// `TransformCreateTriggerStmt`: `TRIGGER [IF NOT EXISTS] name timing event ON table
    /// [REFERENCING ...] [FOR EACH ...] body` (bound in a later milestone).
    pub(super) fn transform_create_trigger_stmt(&mut self, parse_result: &ParseResult) -> Result<CreateInfo> {
        // 'TRIGGER' IfNotExists? TriggerName TriggerTiming TriggerEvent 'ON' BaseTableName
        // ReferencingClause? ForEachClause? TriggerBody
        let list = parse_result.list()?;
        let if_not_exists = list.has(1)?;
        let trigger_name = self.transform_identifier_or_keyword(list.child(2)?)?;
        let timing = match list.child(3)?.list()?.choice(0)?.name {
            "TriggerBefore" => TriggerTiming::Before,
            "TriggerInsteadOf" => TriggerTiming::InsteadOf,
            _ => TriggerTiming::After,
        };
        // TriggerEvent <- TriggerEventUpdateOf / TriggerEventInsert / TriggerEventDelete / TriggerEventUpdate
        let event = list.child(4)?.list()?.choice(0)?;
        let (event_type, columns) = match event.name {
            "TriggerEventDelete" => (TriggerEventType::DeleteEvent, Vec::new()),
            "TriggerEventUpdate" => (TriggerEventType::UpdateEvent, Vec::new()),
            "TriggerEventUpdateOf" => {
                // 'UPDATE' 'OF' TriggerColumnList, TriggerColumnList <- List(ColId)
                let mut columns = Vec::new();
                for column in event.list()?.child(2)?.list()?.child(0)?.list_elements()? {
                    let column: String = self.transform(column)?;
                    columns.push(ByteString::from(column));
                }
                (TriggerEventType::UpdateEvent, columns)
            }
            _ => (TriggerEventType::InsertEvent, Vec::new()),
        };
        let BaseTable(base_table) = self.transform_child(list, 6)?;
        let (referencing_new_table, referencing_old_table) = match list.optional(7)? {
            Some(referencing) => self.transform_referencing_clause(referencing)?,
            None => (ByteString::new(), ByteString::new()),
        };
        let for_each = match list.optional(8)? {
            Some(for_each) if for_each.list()?.choice(0)?.name == "ForEachRow" => TriggerForEach::Row,
            _ => TriggerForEach::Statement,
        };
        // TriggerBody <- InsertStatement / UpdateStatement / DeleteStatement / MergeIntoStatement
        let body: SqlStatement = self.transform(list.child(9)?.list()?.choice(0)?)?;
        let trigger_action = super::select::dml_query_node(body.kind)
            .ok_or_else(|| Error::parser("Trigger body must be an INSERT, UPDATE, or DELETE statement"))?;
        let mut info = super::create_table::create_info(
            SchemaKey::default(),
            CreateInfoKind::Trigger(Box::new(CreateTriggerInfo {
                trigger_name: trigger_name.into(),
                base_table,
                timing,
                event_type,
                columns,
                for_each,
                trigger_action: Some(Box::new(trigger_action)),
                referencing_new_table,
                referencing_old_table,
            })),
        );
        info.on_conflict = super::create_table::on_create_conflict(if_not_exists);
        Ok(info)
    }

    /// `TransformReferencingClause`: `REFERENCING NEW|OLD TABLE AS name [NEW|OLD TABLE AS
    /// name]`, the new and the old table aliases.
    fn transform_referencing_clause(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<(ByteString, ByteString)> {
        // 'REFERENCING' ReferencingItem ReferencingItem?
        let referencing = parse_result.list()?;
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
        Ok((
            new_table.unwrap_or_default().into(),
            old_table.unwrap_or_default().into(),
        ))
    }

    /// `TransformDropTrigger`: `DROP TRIGGER [IF EXISTS] name ON table` (bound in a later
    /// milestone).
    pub(super) fn transform_drop_trigger(&mut self, parse_result: &ParseResult) -> Result<DropInfo> {
        // 'TRIGGER' IfExists? TriggerName 'ON' BaseTableName
        let list = parse_result.list()?;
        let if_exists = list.has(1)?;
        let trigger_name = self.transform_identifier_or_keyword(list.child(2)?)?;
        let BaseTable(base_table) = self.transform_child(list, 4)?;
        Ok(DropInfo {
            catalog_type: CatalogType::TriggerEntry,
            catalog: ByteString::new(),
            schema: roastedduck_ast::SchemaKey::default(),
            name: trigger_name.into(),
            if_not_found: if if_exists {
                OnEntryNotFound::ReturnNull
            } else {
                OnEntryNotFound::ThrowException
            },
            cascade: false,
            allow_drop_internal: false,
            extra_drop_info: Some(Box::new(ExtraDropInfo::Trigger(ExtraDropTriggerInfo {
                base_table: Some(Box::new(base_table)),
            }))),
            qualified_name: roastedduck_ast::QualifiedName::default(),
        })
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

    /// `TransformNearestJoinAliased` / `TransformNearestJoinBare` (`BuildNearestJoin`):
    /// `[JoinType] JOIN ref [APPROX | EXACT] NEAREST [k] BY DISTANCE | SIMILARITY expr`, a
    /// NEAREST join (bound in a later milestone).
    pub(super) fn transform_nearest_join(&mut self, parse_result: &ParseResult) -> Result<TableRef> {
        // JoinType? 'JOIN' ref ApproxOrExact? 'NEAREST' NumberLiteral? 'BY' DistanceOrSimilarity Expression
        let list = parse_result.list()?;
        let join_type: JoinType = self.transform_optional(list, 0)?.unwrap_or(JoinType::Inner);
        let right: TableRef = self.transform_child(list, 2)?;
        // ApproxOrExact <- NearestApprox / NearestExact
        let approx = match list.optional(3)? {
            Some(approx_or_exact) => approx_or_exact.list()?.choice(0)?.name == "NearestApprox",
            None => false,
        };
        let number: Option<ParsedExpression> = self.transform_optional(list, 5)?;
        // DistanceOrSimilarity <- NearestDistance / NearestSimilarity
        let order_type = if list.child(7)?.list()?.choice(0)?.name == "NearestSimilarity" {
            OrderType::Descending
        } else {
            OrderType::Ascending
        };
        let ranking_expression: ParsedExpression = self.transform_child(list, 8)?;
        if join_type != JoinType::Inner && join_type != JoinType::Left {
            return Err(Error::parser(format!(
                "NEAREST BY only supports INNER and LEFT OUTER joins, not {}",
                join_type.name()
            )));
        }
        let mut nearest_count = 1;
        if let Some(number) = number
            && let ParsedExpressionKind::Constant(constant) = &number.kind
        {
            // `Literal::TryGetInt64`: only an integer counts
            let count = constant.literal.try_get_i64().unwrap_or(0);
            if count < 1 {
                return Err(Error::parser(format!(
                    "NEAREST expects a positive integer literal, got \"{}\"",
                    constant.value()?.to_varchar()?
                )));
            }
            nearest_count = count.unsigned_abs();
        }
        Ok(build::table_ref(TableRefKind::Join(Box::new(JoinRef {
            left: Box::new(build::empty_table_ref()),
            right: Box::new(right),
            condition: None,
            join_type,
            ref_type: JoinRefType::Nearest,
            using_columns: Vec::new(),
            delim_flipped: false,
            duplicate_eliminated_columns: Vec::new(),
            is_implicit: false,
            ranking_expression: Some(Box::new(ranking_expression)),
            nearest_count,
            nearest_order_type: order_type,
            nearest_approx: approx,
        }))))
    }

    /// `TransformNearestValuesRef`: `VALUES ...` as the target of a NEAREST join.
    pub(super) fn transform_nearest_values_ref(&mut self, parse_result: &ParseResult) -> Result<TableRef> {
        let values: SelectStatement = self.transform_child(parse_result.list()?, 0)?;
        Ok(build::subquery_ref(values))
    }

    /// `TransformNearestTableFunction`: `[LATERAL] f(args) [WITH ORDINALITY]`.
    pub(super) fn transform_nearest_table_function(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<TableRef> {
        let list = parse_result.list()?;
        let function: QualifiedName = self.transform_child(list, 1)?;
        let arguments: Vec<ParsedExpression> = self.transform_child(list, 2)?;
        Ok(super::select::table_function_ref(
            &function,
            arguments,
            list.has(3)?,
        ))
    }

    /// `TransformNearestTableSubquery`: `[LATERAL] (subquery)`.
    pub(super) fn transform_nearest_table_subquery(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<TableRef> {
        self.transform_child(parse_result.list()?, 1)
    }

    /// `TransformNearestBaseTableRef`: `table [AT (...)] [sample]`.
    pub(super) fn transform_nearest_base_table_ref(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<TableRef> {
        let list = parse_result.list()?;
        let super::nodes::BaseTable(mut result) = self.transform_child(list, 0)?;
        if let Some(at_clause) = self.transform_optional::<AtClause>(list, 1)?
            && let TableRefKind::BaseTable(base) = &mut result.kind
        {
            base.at_clause = Some(Box::new(at_clause));
        }
        if let Some(sample) = self.transform_optional(list, 2)? {
            result.sample = Some(Box::new(sample));
        }
        Ok(result)
    }

    /// `TransformNearestParensTableRef`: `(table ref) [sample]`; with a sample it is
    /// `(SELECT * FROM ref)` sampled.
    pub(super) fn transform_nearest_parens_table_ref(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<TableRef> {
        let list = parse_result.list()?;
        let table_ref: TableRef = self.transform(list.child(0)?.parens_content()?)?;
        let Some(sample) = self.transform_optional::<SampleOptions>(list, 1)? else {
            return Ok(table_ref);
        };
        let mut subquery = build::subquery_ref(super::select::select_star_from(table_ref));
        subquery.sample = Some(Box::new(sample));
        Ok(subquery)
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
