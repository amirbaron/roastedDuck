//! The transform functions of DuckDB's `transform_describe.cpp`: `SHOW`, `DESCRIBE` and
//! `SUMMARIZE`, which select `*` from a `ShowRef`.

use crate::build;

use super::prelude::*;

/// `ShowRef()`: a `DESCRIBE` of nothing yet.
const fn show_ref() -> ShowRef {
    ShowRef {
        table_name: ByteString::new(),
        query: None,
        show_type: ShowType::Describe,
        catalog_name: ByteString::new(),
        schema_name: ByteString::new(),
    }
}

/// `make_uniq<BaseTableRef>()` with a table name.
fn base_table_ref(table_name: String) -> TableRef {
    build::table_ref(TableRefKind::BaseTable(Box::new(BaseTableRef {
        schema_name: ByteString::new(),
        table_name: table_name.into(),
        column_name_alias: Vec::new(),
        catalog_name: ByteString::new(),
        at_clause: None,
    })))
}

/// `SELECT * FROM from_table`.
fn select_star_from(from_table: TableRef) -> QueryNode {
    let mut select_node = build::select_node();
    select_node.select_list.push(build::star());
    *select_node.from_table = from_table;
    build::query_node(QueryNodeKind::Select(Box::new(select_node)))
}

/// `SELECT * FROM` the show ref.
fn select_star_from_show(showref: ShowRef) -> QueryNode {
    select_star_from(build::table_ref(TableRefKind::Show(Box::new(showref))))
}

/// What follows `SHOW` / `DESCRIBE` / `SUMMARIZE` (DuckDB's `DescribeTarget`).
#[derive(Clone, Debug, Default)]
pub(crate) struct DescribeTarget {
    pub is_table_name: bool,
    pub table_name: String,
    pub table_ref: Option<TableRef>,
}

/// `HasNoTarget`: nothing follows the keyword.
const fn has_no_target(target: &DescribeTarget) -> bool {
    !target.is_table_name && target.table_ref.is_none()
}

/// `SetShowAllTables`: the "list all tables" form (bare `SHOW`/`DESCRIBE` and `SHOW ALL
/// TABLES`), recognized by the binder by name.
fn set_show_all_tables(showref: &mut ShowRef) {
    showref.table_name = "__show_tables_expanded".into();
    showref.show_type = ShowType::ShowUnqualified;
}

/// `BuildDescribeSelect`: describe the columns of a query (`DESCRIBE (query)`,
/// `SUMMARIZE (query)` and the deprecated `SHOW (query)`).
fn build_describe_select(show_type: ShowType, select_statement: SelectStatement) -> QueryNode {
    let mut showref = show_ref();
    showref.show_type = show_type;
    showref.query = Some(select_statement.node);
    select_star_from_show(showref)
}

/// `TrySetSpecialShowForm`: the MySQL forms `[SHOW|DESCRIBE] DATABASES|SCHEMAS|TABLES|
/// VARIABLES`, which the binder dispatches to a pragma.
fn try_set_special_show_form(showref: &mut ShowRef, relation: &TableRef) -> bool {
    let TableRefKind::BaseTable(base_table) = &relation.kind else {
        return false;
    };
    if !base_table.schema_name.is_empty() {
        // A qualified name is never a special form.
        return false;
    }
    let name = base_table.table_name.to_ascii_lowercase();
    if !matches!(name.as_bytes(), b"databases" | b"tables" | b"schemas" | b"variables") {
        return false;
    }
    showref.table_name = byte_format!("\"{name}\"");
    showref.show_type = ShowType::ShowUnqualified;
    true
}

/// `SetDescribeQuery`: describe the columns of a relation by binding `SELECT * FROM
/// relation`.
fn set_describe_query(showref: &mut ShowRef, relation: TableRef) {
    showref.query = Some(Box::new(select_star_from(relation)));
}

/// `BuildShowByName`: the show ref of `SHOW target`.
///
/// DuckDB 2.0.1 parses a bare `SHOW name` as `ShowType::SHOW` (a setting first, then a
/// table); roastedDuck's parse tree has no such show type yet, so a bare name describes the
/// table as in 1.5.6.
fn build_show_by_name(show_type: ShowType, show_target: Option<DescribeTarget>) -> ShowRef {
    let mut showref = show_ref();
    showref.show_type = show_type;
    let Some(target) = show_target.filter(|target| !has_no_target(target)) else {
        // A bare "SHOW" lists all tables.
        set_show_all_tables(&mut showref);
        return showref;
    };
    if target.is_table_name {
        // "SHOW 'literal'": the string names the table directly.
        showref.table_name = target.table_name.into();
        return showref;
    }
    let Some(table_ref) = target.table_ref else {
        return showref;
    };
    if try_set_special_show_form(&mut showref, &table_ref) {
        return showref;
    }
    set_describe_query(&mut showref, table_ref);
    showref
}

/// `BuildDescribeByName`: the show ref of `DESCRIBE target` / `SUMMARIZE target`.
fn build_describe_by_name(show_type: ShowType, describe_target: Option<DescribeTarget>) -> Result<ShowRef> {
    let mut showref = show_ref();
    showref.show_type = show_type;
    let Some(target) = describe_target.filter(|target| !has_no_target(target)) else {
        // A bare "DESCRIBE" lists all tables; "SUMMARIZE" requires a target.
        if show_type == ShowType::Summary {
            return Err(Error::parser("Expected table name with SUMMARIZE"));
        }
        set_show_all_tables(&mut showref);
        return Ok(showref);
    };
    if target.is_table_name {
        // "DESCRIBE 'literal'": the string names the table directly.
        showref.table_name = target.table_name.into();
        return Ok(showref);
    }
    let Some(table_ref) = target.table_ref else {
        return Ok(showref);
    };
    if try_set_special_show_form(&mut showref, &table_ref) {
        return Ok(showref);
    }
    set_describe_query(&mut showref, table_ref);
    Ok(showref)
}

impl PegTransformer {
    /// `TransformDescribeStatement`: `ShowTables / ShowSelect / ShowAllTables /
    /// ShowQualifiedName`.
    pub(super) fn transform_describe_statement(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<SelectStatement> {
        let node: QueryNode = self.transform(parse_result.list()?.choice(0)?)?;
        Ok(build::select_statement(node))
    }

    /// `TransformDescribeSelect`: `DescribeOrSummarize SelectStatementInternal`.
    pub(super) fn transform_describe_select(&mut self, parse_result: &ParseResult) -> Result<QueryNode> {
        let list = parse_result.list()?;
        let show_type: ShowType = self.transform_enum_value(list.child(0)?)?;
        let select_statement: SelectStatement = self.transform_child(list, 1)?;
        Ok(build_describe_select(show_type, select_statement))
    }

    /// `TransformShowDeprecatedSelect`: `ShowRule SelectStatementInternal`.
    pub(super) fn transform_show_deprecated_select(&mut self, parse_result: &ParseResult) -> Result<QueryNode> {
        self.transform_describe_select(parse_result)
    }

    /// `TransformShowTables`: `ShowOrDescribe TABLES FROM QualifiedName`.
    pub(super) fn transform_show_tables(&mut self, parse_result: &ParseResult) -> Result<QueryNode> {
        let list = parse_result.list()?;
        let mut showref = show_ref();
        showref.show_type = ShowType::ShowFrom;
        let qualified_name: QualifiedName = self.transform_child(list, 3)?;
        if !qualified_name.catalog.is_empty() {
            return Err(Error::parser(
                "Expected \"SHOW TABLES FROM database\", \"SHOW TABLES FROM schema\", or \"SHOW TABLES FROM \
                 database.schema\"",
            ));
        }
        if qualified_name.schema.is_empty() {
            showref.schema_name = qualified_name.name;
        } else {
            showref.catalog_name = qualified_name.schema;
            showref.schema_name = qualified_name.name;
        }
        Ok(select_star_from_show(showref))
    }

    /// `TransformShowAllTables`: `ShowOrDescribe ALL TABLES`.
    pub(super) fn transform_show_all_tables(&mut self, _parse_result: &ParseResult) -> Result<QueryNode> {
        let mut result = show_ref();
        // Legacy reasons, see bind_showref.cpp.
        result.table_name = "__show_tables_expanded".into();
        result.show_type = ShowType::ShowUnqualified;
        Ok(select_star_from_show(result))
    }

    /// `TransformShowByName`: `ShowRule ShowTarget?`.
    pub(super) fn transform_show_by_name(&mut self, parse_result: &ParseResult) -> Result<QueryNode> {
        let list = parse_result.list()?;
        let show_type: ShowType = self.transform_enum_value(list.child(0)?)?;
        let target = list.optional(1)?.map(|target| self.transform(target)).transpose()?;
        Ok(select_star_from_show(build_show_by_name(show_type, target)))
    }

    /// `TransformDescribeByName`: `DescribeOrSummarize DescribeTarget?`.
    pub(super) fn transform_describe_by_name(&mut self, parse_result: &ParseResult) -> Result<QueryNode> {
        let list = parse_result.list()?;
        let show_type: ShowType = self.transform_enum_value(list.child(0)?)?;
        let target = list.optional(1)?.map(|target| self.transform(target)).transpose()?;
        Ok(select_star_from_show(build_describe_by_name(show_type, target)?))
    }

    /// `FinalizeShowTargetTrampoline`: `ShowDeprecatedQualifiedTableName / ShowSettingName /
    /// DescribeStringLiteral / ShowSpecialForm`; the special forms (keywords) carry no
    /// target.
    pub(super) fn transform_show_target(&mut self, parse_result: &ParseResult) -> Result<DescribeTarget> {
        let choice = parse_result.list()?.choice(0)?;
        if choice.name == "ShowSpecialForm" {
            return Ok(DescribeTarget::default());
        }
        self.transform(choice)
    }

    /// `TransformShowSettingName`: a bare `SHOW name`, an unqualified relation or setting.
    pub(super) fn transform_show_setting_name(&mut self, parse_result: &ParseResult) -> Result<DescribeTarget> {
        let setting_name: String = self.transform(parse_result.list()?.child(0)?)?;
        Ok(DescribeTarget {
            table_ref: Some(base_table_ref(setting_name)),
            ..DescribeTarget::default()
        })
    }

    /// `TransformShowDeprecatedQualifiedTableName` and `TransformDescribeBaseTableName`: a
    /// (qualified) table name always describes a table.
    pub(super) fn transform_describe_base_table_name(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<DescribeTarget> {
        let BaseTable(table) = self.transform(parse_result.list()?.child(0)?)?;
        Ok(DescribeTarget {
            table_ref: Some(table),
            ..DescribeTarget::default()
        })
    }

    /// `TransformDescribeStringLiteral`: `StringLiteral`, the name of the table.
    pub(super) fn transform_describe_string_literal(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<DescribeTarget> {
        let string_literal: String = self.transform(parse_result.list()?.child(0)?)?;
        if string_literal.is_empty() {
            return Err(Error::parser("Expected a table name, but got an empty string"));
        }
        Ok(DescribeTarget {
            is_table_name: true,
            table_name: string_literal,
            table_ref: None,
        })
    }

    /// `TransformShowOrDescribe`: `ShowRule / DescribeRule`.
    pub(super) fn transform_show_or_describe(&mut self, parse_result: &ParseResult) -> Result<ShowType> {
        Self::transform_enum(parse_result.list()?.choice(0)?)
    }

    /// `TransformSummarize`: `SummarizeRule`.
    pub(super) fn transform_summarize(&mut self, parse_result: &ParseResult) -> Result<ShowType> {
        Self::transform_enum(parse_result.list()?.child(0)?)
    }
}
