//! The transform functions of DuckDB's `transform_describe.cpp`: `SHOW`, `DESCRIBE` and
//! `SUMMARIZE`, which select `*` from a `ShowRef`.

use crate::build;

use super::prelude::*;

/// `ShowRef()`: a `DESCRIBE` of nothing yet.
const fn show_ref() -> ShowRef {
    ShowRef {
        query: None,
        show_type: ShowType::Describe,
        qualified_name: ast::QualifiedName { path: Vec::new() },
    }
}

/// `ShowRef::SetTableName`.
fn set_table_name(showref: &mut ShowRef, name: impl Into<ByteString>) {
    showref.qualified_name = showref.qualified_name.with_name(name);
}

/// `make_uniq<BaseTableRef>()` with a table name.
fn base_table_ref(table_name: String) -> TableRef {
    build::table_ref(TableRefKind::BaseTable(Box::new(BaseTableRef::new(
        "", "", table_name,
    ))))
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
    set_table_name(showref, "__show_tables_expanded");
    showref.show_type = ShowType::ShowSpecial;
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
    if !base_table.schema_name().clone().is_empty() {
        // A qualified name is never a special form.
        return false;
    }
    let name = base_table.table_name().clone().to_ascii_lowercase();
    if !matches!(
        name.as_bytes(),
        b"databases" | b"tables" | b"schemas" | b"variables"
    ) {
        return false;
    }
    set_table_name(showref, byte_format!("\"{name}\""));
    showref.show_type = ShowType::ShowSpecial;
    true
}

/// `SetDescribeQuery`: describe the columns of a relation by binding `SELECT * FROM
/// relation`.
fn set_describe_query(showref: &mut ShowRef, relation: TableRef) {
    showref.query = Some(Box::new(select_star_from(relation)));
}

/// `BuildShowByName`: the show ref of `SHOW target`. `SHOW` is settings-first: a bare
/// name is offered to the binder as a setting (falling back to describing a table); a
/// qualified name or the special forms describe or list directly.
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
        set_table_name(&mut showref, target.table_name);
        return showref;
    }
    let Some(table_ref) = target.table_ref else {
        return showref;
    };
    if try_set_special_show_form(&mut showref, &table_ref) {
        return showref;
    }
    let TableRefKind::BaseTable(base_table) = &table_ref.kind else {
        set_describe_query(&mut showref, table_ref);
        return showref;
    };
    if !base_table.schema_name().is_empty() {
        // "SHOW cat.tbl" (deprecated): a qualified name can't be a setting, so record it and
        // describe the table via a query.
        showref.qualified_name = base_table.qualified_name.clone();
        set_describe_query(&mut showref, table_ref);
        return showref;
    }
    // A bare "SHOW name" is settings-first: name the table so the binder tries a setting.
    let name = base_table.table_name().clone();
    set_table_name(&mut showref, name);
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
        set_table_name(&mut showref, target.table_name);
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
        // `QualifiedName(qualified_name.Path(), Identifier())`
        let mut path = qualified_name.path();
        path.push(ByteString::new());
        showref.qualified_name = ast::QualifiedName::from_path(path);
        Ok(select_star_from_show(showref))
    }

    /// `TransformShowAllTables`: `ShowOrDescribe ALL TABLES`.
    pub(super) fn transform_show_all_tables(&mut self, _parse_result: &ParseResult) -> Result<QueryNode> {
        let mut result = show_ref();
        set_show_all_tables(&mut result);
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
