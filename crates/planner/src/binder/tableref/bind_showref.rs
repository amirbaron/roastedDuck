//! `DESCRIBE query`, `SHOW ...` (DuckDB's `bind_showref.cpp`): describing a query binds
//! it and materialises one row per output column; SHOW of catalog objects binds the
//! query DuckDB generates for it.

use std::sync::Arc;

use roastedduck_ast::{QueryNode, ShowRef, ShowType, SqlStatementKind, SubqueryRef};
use roastedduck_catalog::EntryKind;
use roastedduck_common::{ByteString, Error, Result, STANDARD_VECTOR_SIZE};
use roastedduck_types::{DataChunk, LogicalType, Value};

use super::bind_subquery_ref;
use crate::ColumnBinding;
use crate::binder::query_node::bind_node;
use crate::binder::{BindScope, BoundStatement};
use crate::operator::{LogicalKind, LogicalOperator};

/// The catalog column a query's output column comes from, if it can be traced through
/// projections and pass-through operators (DuckDB's `FindBaseTableColumn`).
fn find_base_table_column(
    op: &LogicalOperator,
    binding: ColumnBinding,
) -> Option<(Arc<roastedduck_catalog::CatalogEntry>, usize)> {
    match &op.kind {
        LogicalKind::Projection { table_index } => {
            if binding.table_index != *table_index {
                return None;
            }
            let expression = op.expressions.get(usize::try_from(binding.column_index).ok()?)?;
            let column = expression.as_column_ref()?;
            find_base_table_column(op.children.first()?, column.binding)
        }
        LogicalKind::Limit { .. }
        | LogicalKind::Order { .. }
        | LogicalKind::TopN { .. }
        | LogicalKind::Sample { .. }
        | LogicalKind::Distinct { .. }
        | LogicalKind::Filter { .. }
        | LogicalKind::ComparisonJoin(_)
        | LogicalKind::AnyJoin { .. }
        | LogicalKind::CrossProduct => op
            .children
            .iter()
            .find_map(|child| find_base_table_column(child, binding)),
        LogicalKind::Get(get) => {
            if get.table_index != binding.table_index {
                return None;
            }
            let table = get.table.as_ref()?;
            let EntryKind::Table(entry) = &table.kind else {
                return None;
            };
            let column = get.column_ids.get(usize::try_from(binding.column_index).ok()?)?;
            // Virtual columns (like `rowid`) have no column definition.
            let index = usize::try_from(column.index).ok()?;
            (index < entry.columns.len()).then(|| (Arc::clone(table), index))
        }
        _ => None,
    }
}

/// `PragmaTableInfo::GetColumnInfo` in the form of `pragma_show`: name, type, nullability,
/// key (`PRI` / `UNI`), default and extra of a table column.
fn table_column_info(table: &roastedduck_catalog::TableEntry, column: usize) -> Result<[Value; 6]> {
    let definition = table
        .columns
        .get(column)
        .ok_or_else(|| Error::internal("traced column out of range"))?;
    // `ColumnConstraintInfo`: the UNIQUE / PRIMARY KEY constraints on the column.
    let (mut pk, mut unique) = (false, false);
    for constraint in &table.constraints {
        let roastedduck_ast::Constraint::Unique(constraint) = constraint else {
            continue;
        };
        let covers = if constraint.index.0 == u64::MAX {
            constraint
                .columns
                .iter()
                .any(|name| definition.name.eq_ignore_ascii_case(name))
        } else {
            constraint.index.0 == column as u64
        };
        if covers {
            if constraint.is_primary_key {
                pk = true;
            } else {
                unique = true;
            }
        }
    }
    let null = Value::null(LogicalType::VARCHAR);
    let key = if pk {
        Value::varchar("PRI")
    } else if unique {
        Value::varchar("UNI")
    } else {
        null.clone()
    };
    // `DefaultValue`: the generated expression or the default.
    let default = match definition
        .generated
        .as_ref()
        .or(definition.default_value.as_ref())
    {
        Some(expression) => Value::try_varchar(expression.to_sql_bytes().as_bytes())?,
        None => null.clone(),
    };
    Ok([
        Value::try_varchar(definition.name.as_bytes())?,
        Value::try_varchar(definition.logical_type.to_bytes().as_bytes())?,
        Value::varchar(if table.not_null_columns.contains(&column) {
            "NO"
        } else {
            "YES"
        }),
        key,
        default,
        null,
    ])
}

/// `DESCRIBE query` (DuckDB's `Binder::BindShowQuery`).
fn bind_show_query(scope: &mut BindScope<'_>, query: &mut QueryNode) -> Result<BoundStatement> {
    let mut child_binder = scope.binder.child()?;
    let mut plan = {
        let mut child_scope = BindScope {
            binder: &mut child_binder,
            outer: Some(&mut *scope),
        };
        bind_node(&mut child_scope, query)?
    };
    crate::operator::sync_column_ids(&mut plan.plan);
    let names = ["column_name", "column_type", "null", "key", "default", "extra"]
        .map(ByteString::from)
        .to_vec();
    let types = vec![LogicalType::VARCHAR; 6];
    let bindings = plan.plan.column_bindings();
    let mut chunks = Vec::new();
    let mut rows: Vec<[Value; 6]> = Vec::new();
    for (column_index, (alias, ty)) in plan.names.iter().zip(&plan.types).enumerate() {
        let traced = bindings
            .get(column_index)
            .and_then(|binding| find_base_table_column(&plan.plan, *binding));
        let row = match traced {
            Some((entry, column)) => {
                let EntryKind::Table(table) = &entry.kind else {
                    return Err(Error::internal("traced column is not a table column"));
                };
                let mut row = table_column_info(table, column)?;
                // The alias replaces the base column's name.
                row[0] = Value::try_varchar(alias.as_bytes())?;
                row
            }
            None => [
                Value::try_varchar(alias.as_bytes())?,
                Value::try_varchar(ty.to_bytes().as_bytes())?,
                Value::varchar("YES"),
                Value::null(LogicalType::VARCHAR),
                Value::null(LogicalType::VARCHAR),
                Value::null(LogicalType::VARCHAR),
            ],
        };
        rows.push(row);
    }
    for batch in rows.chunks(STANDARD_VECTOR_SIZE) {
        let mut chunk = DataChunk::with_types(&types, batch.len());
        for (row_index, row) in batch.iter().enumerate() {
            for (column, value) in row.iter().enumerate() {
                chunk.column_mut(column).set_value(row_index, value)?;
            }
        }
        chunk.set_len(batch.len());
        chunks.push(chunk);
    }
    let table_index = scope.binder.generate_table_index();
    scope.binder.bind_context.add_generic_binding(
        table_index,
        "__show_select",
        names.clone(),
        types.clone(),
    )?;
    let plan = LogicalOperator::new(LogicalKind::ChunkGet {
        table_index,
        chunk_types: types.clone(),
        collection: chunks.into(),
    });
    Ok(BoundStatement::new(plan, names, types))
}

/// SQL text as a literal (DuckDB's `SQLString`).
fn sql_string(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// DuckDB's `PragmaShowTablesExpanded`: the query of `SHOW ALL TABLES` and
/// `PRAGMA show_tables_expanded`.
pub const SHOW_TABLES_EXPANDED: &str = "\n\tSELECT\n\t\tt.database_name AS database,\n\t\tt.schema_name AS schema,\n\t\tt.table_name AS \
                                     name,\n\t\tLIST(c.column_name order by c.column_index) AS column_names,\n\t\tLIST(c.data_type \
                                     order by c.column_index) AS column_types,\n\t\tFIRST(t.temporary) AS temporary,\n\tFROM \
                                     duckdb_tables t\n\tJOIN duckdb_columns c\n\tUSING (table_oid)\n\tGROUP BY database, schema, \
                                     name, t.table_oid\n\n\tUNION ALL\n\n\tSELECT\n\t\tv.database_name AS database,\n\t\tv.schema_name AS \
                                     schema,\n\t\tv.view_name AS name,\n\t\tLIST(c.column_name order by c.column_index) AS \
                                     column_names,\n\t\tLIST(c.data_type order by c.column_index) AS column_types,\n\t\t\
                                     FIRST(v.temporary) AS temporary,\n\tFROM duckdb_views v\n\tJOIN duckdb_columns c\n\tON \
                                     (v.view_oid=c.table_oid)\n\tGROUP BY database, schema, name, v.view_oid\n\n\tORDER BY database, \
                                     schema, name\n\t";

// C++ reparses SHOW's generated filter as a VARCHAR literal. Keep the catalog
// identity raw, and validate only this literal boundary (like Value(string)).
fn show_filter_literal(bytes: &[u8]) -> Result<String> {
    let value = Value::try_varchar(bytes)?;
    let text = value
        .as_str()
        .ok_or_else(|| Error::internal("validated SHOW literal is not VARCHAR text"))?;
    Ok(sql_string(text))
}

/// DuckDB's `PragmaShowTables(filter)`: the tables and views the filter selects.
fn pragma_show_tables(filter: &str) -> String {
    let where_clause = format!("WHERE {filter}");
    format!(
        "\n\twith \"tables\" as\n\t(\n\t\tSELECT table_name as \"name\"\n\t\tFROM duckdb_tables\n\t\t{where_clause}\n\t), \
         \"views\" as\n\t(\n\t\tSELECT view_name as \"name\"\n\t\tFROM duckdb_views\n\t\t{where_clause}\n\t), db_objects \
         as\n\t(\n\t\tSELECT \"name\" FROM \"tables\"\n\t\tUNION ALL\n\t\tSELECT \"name\" FROM \"views\"\n\t)\n\tSELECT \
         \"name\"\n\tFROM db_objects\n\tORDER BY \"name\";"
    )
}

/// The schema with key `schema` of `catalog` (`Catalog::GetSchema` with a schema path), if
/// it exists.
fn find_schema(
    scope: &BindScope<'_>,
    catalog: &[u8],
    schema: &roastedduck_ast::SchemaKey,
) -> Result<Option<(ByteString, Arc<roastedduck_catalog::CatalogEntry>)>> {
    let Some(found) = scope.context.catalog(catalog) else {
        return Ok(None);
    };
    let entry = if schema.is_nested() {
        found.schema(&scope.context.transaction, schema)
    } else {
        found.lookup_schema(&scope.context.function_client, &scope.context.transaction, schema)?
    };
    Ok(entry.map(|entry| (ByteString::from(found.name().as_ref()), entry)))
}

/// `SHOW TABLES`, `SHOW <table>` and friends (DuckDB's `Binder::BindDescribeTable`).
fn bind_show_table(scope: &mut BindScope<'_>, show: &ShowRef) -> Result<BoundStatement> {
    let lname = show.table_name().clone().to_ascii_lowercase();
    let sql = match lname.as_bytes() {
        b"\"databases\"" => {
            "SELECT database_name FROM duckdb_databases() WHERE NOT internal ORDER BY database_name;"
                .to_owned()
        }
        b"\"schemas\"" => {
            // The current schema by its object ids, as nested schemas share names.
            let catalog = scope.context.default_catalog();
            let schema = scope.context.default_schema();
            let current = match find_schema(scope, &catalog, &schema)? {
                Some((_, entry)) => {
                    let database_oid = scope.context.catalog(&catalog).map_or(0, |catalog| catalog.oid());
                    format!("(schema.oid = {} AND schema.database_oid = {database_oid})", entry.oid)
                }
                None => "false".to_owned(),
            };
            format!(
                "SELECT schema.database_name, schema.schema_name, {current} \"current\" FROM duckdb_schemas() schema \
                 JOIN duckdb_databases dbs USING (database_oid) WHERE dbs.internal = false ORDER BY all;"
            )
        }
        b"\"tables\"" => {
            // The schemas of the search path, by their object ids.
            let mut schemas = Vec::new();
            for (catalog, schema) in scope.context.full_search_path() {
                if let Some((catalog_name, entry)) = find_schema(scope, &catalog, &schema)? {
                    schemas.push(format!(
                        "(database_name = {} AND schema_oid = {})",
                        show_filter_literal(&catalog_name)?,
                        entry.oid
                    ));
                }
            }
            pragma_show_tables(&if schemas.is_empty() {
                "false".to_owned()
            } else {
                schemas.join(" OR ")
            })
        }
        _ if show.show_type == ShowType::ShowFrom => {
            // `SHOW TABLES FROM [catalog.][schema path]`: a lone name is a catalog or a schema
            // (`BindSchemaOrCatalog`); of several, the first is the catalog when it names one.
            let mut schema_path: Vec<ByteString> =
                show.qualified_name.path[..show.qualified_name.path.len().saturating_sub(1)].to_vec();
            let mut catalog = ByteString::new();
            if schema_path.len() == 1 {
                let (bound_catalog, bound_schema) = scope
                    .context
                    .bind_schema_or_catalog(b"", &roastedduck_ast::SchemaKey::new(&schema_path[0]))?;
                catalog = bound_catalog;
                if bound_schema.is_empty() {
                    schema_path.clear();
                }
            } else if schema_path.len() > 1 && scope.context.catalog(&schema_path[0]).is_some() {
                catalog = schema_path.remove(0);
            }
            let mut schema_oid = None;
            if !schema_path.is_empty() {
                if catalog.is_empty() {
                    catalog = scope.context.catalog_of_schema(&schema_path[0]);
                }
                let key = roastedduck_ast::SchemaKey::from_path(&schema_path);
                let Some((catalog_name, entry)) = find_schema(scope, &catalog, &key)? else {
                    let mut name = show.qualified_name.parent();
                    if name.path.len() == 1 {
                        name.path.insert(0, catalog.clone());
                    }
                    return Err(Error::catalog(roastedduck_common::byte_format!(
                        "SHOW TABLES FROM: No catalog + schema named \"{}\" found.",
                        name.to_sql(roastedduck_ast::QualifiedNameToStringMode::Default)
                    )));
                };
                catalog = catalog_name;
                schema_oid = Some(entry.oid);
            }
            let mut filters = Vec::new();
            if !catalog.is_empty() {
                filters.push(format!(
                    "lower(database_name) = lower({})",
                    show_filter_literal(&catalog)?
                ));
            }
            if let Some(oid) = schema_oid {
                filters.push(format!("schema_oid = {oid}"));
            }
            pragma_show_tables(&filters.join(" AND "))
        }
        b"\"variables\"" => "SELECT * FROM duckdb_variables() ORDER BY name".to_owned(),
        b"__show_tables_expanded" => SHOW_TABLES_EXPANDED.to_owned(),
        _ => format!("SELECT * FROM pragma_show({});", show_filter_literal(&show.table_name().clone())?),
    };
    let mut statements = roastedduck_parser::parse(&sql)?;
    let Some(statement) = statements.pop() else {
        return Err(Error::internal("SHOW query parsed to nothing"));
    };
    let SqlStatementKind::Select(select) = statement.kind else {
        return Err(Error::internal("SHOW query is not a SELECT"));
    };
    let mut subquery = SubqueryRef {
        subquery: Box::new(select),
        column_name_alias: Vec::new(),
    };
    bind_subquery_ref(scope, &mut subquery, b"")
}

/// `SummarizeWrapUnnest`: `unnest(list_value(children...)) AS alias`.
fn summarize_unnest(
    children: Vec<roastedduck_ast::ParsedExpression>,
    alias: &str,
) -> roastedduck_ast::ParsedExpression {
    use crate::expression_binder::function_call;
    let list = function_call("list_value", children);
    function_call("unnest", vec![list]).with_alias(alias)
}

fn summarize_cast(
    child: roastedduck_ast::ParsedExpression,
    ty: LogicalType,
) -> roastedduck_ast::ParsedExpression {
    roastedduck_ast::ParsedExpression::cast(child, ty)
}

/// `SummarizeCreateAggregate`: `CAST(aggregate(column[, modifier]) AS VARCHAR)`.
fn summarize_aggregate(
    aggregate: &str,
    column: &[u8],
    modifier: Option<Value>,
) -> roastedduck_ast::ParsedExpression {
    let mut children = vec![roastedduck_ast::ParsedExpression::column_ref([column])];
    if let Some(modifier) = modifier {
        children.push(roastedduck_ast::ParsedExpression::constant(modifier));
    }
    summarize_cast(
        crate::expression_binder::function_call(aggregate, children),
        LogicalType::VARCHAR,
    )
}

fn summarize_count_star() -> roastedduck_ast::ParsedExpression {
    crate::expression_binder::function_call("count_star", Vec::new())
}

/// `SummarizeCreateNullPercentage`: `CAST(CASE WHEN count_star() > 0 THEN (1 - count(x) /
/// count_star()) * 100 ELSE NULL END AS DECIMAL(9, 2))` on DOUBLEs.
fn summarize_null_percentage(column: &[u8]) -> roastedduck_ast::ParsedExpression {
    use crate::expression_binder::function_call;
    use roastedduck_ast::{ExpressionType, ParsedExpression, ParsedExpressionKind};
    let count_star = summarize_cast(summarize_count_star(), LogicalType::DOUBLE);
    let count = summarize_cast(summarize_aggregate("count", column, None), LogicalType::DOUBLE);
    let ratio = function_call("/", vec![count, count_star]);
    let negated = function_call("-", vec![ParsedExpression::constant(Value::double(1.0)), ratio]);
    let percentage = function_call(
        "*",
        vec![negated, ParsedExpression::constant(Value::double(100.0))],
    );
    let comparison = ParsedExpression::new(
        ExpressionType::CompareGreaterthan,
        ParsedExpressionKind::Comparison(roastedduck_ast::ComparisonExpression {
            left: Box::new(summarize_count_star()),
            right: Box::new(ParsedExpression::constant(Value::bigint(0))),
        }),
    );
    let case = ParsedExpression::new(
        ExpressionType::CaseExpr,
        ParsedExpressionKind::Case(roastedduck_ast::CaseExpression {
            case_checks: vec![roastedduck_ast::CaseCheck {
                when_expr: Box::new(comparison),
                then_expr: Box::new(percentage),
            }],
            else_expr: Box::new(ParsedExpression::constant(Value::null(LogicalType::SQLNULL))),
        }),
    );
    summarize_cast(case, LogicalType::decimal(9, 2))
}

/// `LogicalType::IsTemporal`.
fn is_temporal(ty: &LogicalType) -> bool {
    use roastedduck_types::LogicalTypeId as L;
    matches!(
        ty.id(),
        L::Date
            | L::Time
            | L::TimeNs
            | L::Timestamp
            | L::TimeTz
            | L::TimestampTz
            | L::TimestampTzNs
            | L::TimestampSec
            | L::TimestampMs
            | L::TimestampNs
    )
}

/// `SUMMARIZE query` (DuckDB's `Binder::BindSummarize`): the query is bound once for its
/// columns, then summarized by one aggregate query whose lists are unnested into a row
/// per column.
fn bind_summarize(scope: &mut BindScope<'_>, show: &ShowRef) -> Result<BoundStatement> {
    use roastedduck_ast::{ParsedExpression, TableRef, TableRefKind};
    let query = show
        .query
        .as_deref()
        .cloned()
        .ok_or_else(|| Error::internal("SUMMARIZE without a query"))?;
    let (names, types) = {
        let mut binder = scope.binder.child()?;
        let mut child_scope = BindScope {
            binder: &mut binder,
            outer: Some(&mut *scope),
        };
        let mut copy = query.clone();
        let bound = bind_node(&mut child_scope, &mut copy)?;
        (bound.names, bound.types)
    };
    let mut lists: [Vec<ParsedExpression>; 12] = Default::default();
    for (name, ty) in names.iter().zip(&types) {
        let null = || ParsedExpression::constant(Value::null(LogicalType::SQLNULL));
        // TIME_NS and TIMESTAMPTZ_NS have no avg or approx_quantile overload in SUMMARIZE (2.0.1).
        let numeric_or_temporal = ty.is_numeric()
            || (is_temporal(ty)
                && !matches!(
                    ty.id(),
                    roastedduck_types::LogicalTypeId::TimeNs
                        | roastedduck_types::LogicalTypeId::TimestampTzNs
                ));
        lists[0].push(ParsedExpression::constant(Value::try_varchar(name.as_bytes())?));
        lists[1].push(ParsedExpression::constant(Value::try_varchar(
            ty.to_bytes().as_bytes(),
        )?));
        lists[2].push(summarize_aggregate("min", name, None));
        lists[3].push(summarize_aggregate("max", name, None));
        lists[4].push(summarize_cast(
            summarize_aggregate("approx_count_distinct", name, None),
            LogicalType::BIGINT,
        ));
        lists[5].push(if numeric_or_temporal {
            summarize_aggregate("avg", name, None)
        } else {
            null()
        });
        lists[6].push(if ty.is_numeric() {
            summarize_aggregate("stddev", name, None)
        } else {
            null()
        });
        for (list, fraction) in [(7, 0.25f32), (8, 0.5), (9, 0.75)] {
            lists[list].push(if numeric_or_temporal {
                summarize_aggregate("approx_quantile", name, Some(Value::float(fraction)))
            } else {
                null()
            });
        }
        lists[10].push(summarize_count_star());
        lists[11].push(summarize_null_percentage(name));
    }
    let aliases = [
        "column_name",
        "column_type",
        "min",
        "max",
        "approx_unique",
        "avg",
        "std",
        "q25",
        "q50",
        "q75",
        "count",
        "null_percentage",
    ];
    let select_list = lists
        .into_iter()
        .zip(aliases)
        .map(|(children, alias)| summarize_unnest(children, alias))
        .collect();
    let from_table = TableRef {
        external_dependency: roastedduck_ast::ExternalDependency::default(),
        alias: "summarize_tbl".into(),
        sample: None,
        query_location: None,
        kind: TableRefKind::Subquery(SubqueryRef {
            subquery: Box::new(roastedduck_ast::SelectStatement {
                node: Box::new(query),
                named_param_map: roastedduck_common::CaseInsensitiveMap::default(),
            }),
            column_name_alias: names,
        }),
        query_location_length: 0,
    };
    let node = QueryNode {
        modifiers: Vec::new(),
        cte_map: roastedduck_ast::CommonTableExpressionMap::default(),
        kind: roastedduck_ast::QueryNodeKind::Select(Box::new(roastedduck_ast::SelectNode {
            select_list,
            from_table: Box::new(from_table),
            where_clause: None,
            group_expressions: Vec::new(),
            group_sets: Vec::new(),
            aggregate_handling: roastedduck_ast::AggregateHandling::StandardHandling,
            having: None,
            sample: None,
            qualify: None,
        })),
    };
    let mut subquery = SubqueryRef {
        subquery: Box::new(roastedduck_ast::SelectStatement {
            node: Box::new(node),
            named_param_map: roastedduck_common::CaseInsensitiveMap::default(),
        }),
        column_name_alias: Vec::new(),
    };
    bind_subquery_ref(scope, &mut subquery, b"")
}

/// DuckDB's `Binder::Bind(ShowRef &)`.
pub fn bind_show(scope: &mut BindScope<'_>, show: &mut ShowRef) -> Result<BoundStatement> {
    if show.show_type == ShowType::Summary {
        return bind_summarize(scope, show);
    }
    if show.show_type == ShowType::Show {
        return bind_show_name(scope, show);
    }
    bind_describe(scope, show)
}

/// `Binder::BindDescribe`.
fn bind_describe(scope: &mut BindScope<'_>, show: &mut ShowRef) -> Result<BoundStatement> {
    match &mut show.query {
        Some(query) => bind_show_query(scope, query),
        None => bind_show_table(scope, show),
    }
}

/// `Binder::BindShow`: `SHOW name` shows a setting or describes a table, as `show_behavior`
/// says (`auto`: the table if there is one, else the setting); `SHOW (query)` describes the
/// query.
fn bind_show_name(scope: &mut BindScope<'_>, show: &mut ShowRef) -> Result<BoundStatement> {
    if show.table_name().is_empty() {
        if show.query.is_none() {
            return Err(Error::binder("SHOW requires a setting name, a table name or a query"));
        }
        return bind_describe(scope, show);
    }
    let settings = scope.context.function_client.settings();
    let behavior = settings
        .and_then(|settings| settings.current_setting("show_behavior").ok())
        .and_then(|value| value.to_varchar().ok())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let name = show
        .qualified_name
        .to_sql(roastedduck_ast::QualifiedNameToStringMode::Default);
    // A qualified name cannot be a setting.
    let can_be_setting = show.qualified_name.path.len() <= 1;
    match behavior.as_str() {
        "setting" => {
            if can_be_setting && let Some(result) = try_bind_show_setting(scope, show)? {
                return Ok(result);
            }
            Err(Error::catalog(roastedduck_common::byte_format!(
                "Setting with name \"{name}\" does not exist"
            )))
        }
        "table" => bind_describe(scope, show),
        _ => match bind_describe(scope, show) {
            Err(error) if can_be_setting && error.kind() == roastedduck_common::ErrorKind::Catalog => {
                match try_bind_show_setting(scope, show)? {
                    Some(result) => Ok(result),
                    None => Err(error),
                }
            }
            result => result,
        },
    }
}

/// `Binder::TryBindShowSetting`: the setting's current value as one row, its column named
/// as written.
fn try_bind_show_setting(scope: &mut BindScope<'_>, show: &ShowRef) -> Result<Option<BoundStatement>> {
    let name = show.table_name().clone();
    let Ok(text) = std::str::from_utf8(name.as_bytes()) else {
        return Ok(None);
    };
    let Some(Ok(value)) = scope
        .context
        .function_client
        .settings()
        .map(|settings| settings.current_setting(text))
    else {
        return Ok(None);
    };
    let types = vec![value.logical_type().clone()];
    let names = vec![name];
    let chunk = roastedduck_types::DataChunk::new(vec![roastedduck_types::Vector::constant(&value)?], 1);
    let table_index = scope.binder.generate_table_index();
    scope
        .binder
        .bind_context
        .add_generic_binding(table_index, "__show_setting", names.clone(), types.clone())?;
    let plan = LogicalOperator::new(LogicalKind::ChunkGet {
        table_index,
        chunk_types: types.clone(),
        collection: Arc::from(vec![chunk]),
    });
    Ok(Some(BoundStatement::new(plan, names, types)))
}
