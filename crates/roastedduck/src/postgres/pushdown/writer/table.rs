//! What a query reads from.
use roastedduck_ast::{
    ExpressionListRef, JoinRef, JoinRefType, JoinType, OrdinalityType, ParsedExpressionKind,
    TableFunctionRef, TableRef, TableRefKind,
};
use roastedduck_common::ByteString;
use roastedduck_types::LogicalTypeId as L;

use super::infer::ScopeTables;
use super::names::VALUES_LIST;
use super::read::Reading;
use super::types::{cast_sql, is_integer, is_null};
use super::{Failure, Writer, Written, text, unsupported};
use crate::postgres::pushdown::constants::constant_integer;

impl<'q> Writer<'q> {
    /// ` AS "alias"("column", …)`.
    fn alias(&self, alias: &[u8], columns: &[ByteString]) -> Written {
        let mut sql = String::new();
        if !alias.is_empty() {
            sql = format!(" AS {}", self.identifier(alias)?);
        }
        if !columns.is_empty() {
            sql += &format!("({})", self.identifiers(columns)?);
        }
        Ok(sql)
    }

    /// The tables of a query. DuckDB finds out that one uses those before it; the server has to
    /// be told.
    pub(super) fn table_ref(&mut self, table: &'q TableRef, is_lateral: bool) -> Written {
        match &table.kind {
            TableRefKind::BaseTable(base) => {
                let name = &base.qualified_name;
                let sql = if self.is_cte(name) {
                    self.identifier(name.name())?
                } else {
                    match self.table(name)? {
                        Some(table) => table.sql(),
                        None => {
                            return unsupported(format!("a table that is not known: {}", text(name.name())?));
                        }
                    }
                };
                // Names for the columns need one for the table.
                let alias = if table.alias.is_empty() && !base.column_name_alias.is_empty() {
                    name.name()
                } else {
                    &table.alias
                };
                Ok(sql + &self.alias(alias, &base.column_name_alias)?)
            }
            TableRefKind::Join(join) => {
                let sql = if matches!(join.join_type, JoinType::Semi | JoinType::Anti) {
                    self.semi_join(join)?
                } else {
                    self.join(join)?
                };
                Ok(sql + &self.alias(&table.alias, &[])?)
            }
            TableRefKind::Subquery(subquery) => {
                let keyword = if is_lateral { "LATERAL " } else { "" };
                let sql = format!("{keyword}({})", self.node(&subquery.subquery.node)?);
                if !table.alias.is_empty() {
                    return Ok(sql + &self.alias(&table.alias, &subquery.column_name_alias)?);
                }
                // The server wanted a name for each until version 16.
                let name = match self.unnamed_subqueries {
                    0 => "unnamed_subquery".to_owned(),
                    count => format!("unnamed_subquery{count}"),
                };
                self.unnamed_subqueries += 1;
                Ok(sql + &self.alias(name.as_bytes(), &subquery.column_name_alias)?)
            }
            TableRefKind::ExpressionList(list) => self.values(table, list),
            TableRefKind::TableFunction(function) => {
                let keyword = if is_lateral { "LATERAL " } else { "" };
                Ok(format!("{keyword}{}", self.table_function(table, function)?))
            }
            _ => unsupported("a kind of table"),
        }
    }

    /// The server has no semi joins. The left table keeps its name.
    fn semi_join(&mut self, join: &'q JoinRef) -> Written {
        let (name, columns) = match &join.left.kind {
            TableRefKind::BaseTable(base) => (base.qualified_name.name(), &*base.column_name_alias),
            TableRefKind::Subquery(subquery) => (&join.left.alias, &*subquery.column_name_alias),
            _ => return unsupported("SEMI / ANTI join of several tables"),
        };
        if !columns.is_empty() {
            return unsupported("SEMI / ANTI join with column aliases");
        }
        let Some(condition) = &join.condition else {
            return unsupported("SEMI / ANTI join without a condition");
        };
        let name = if join.left.alias.is_empty() {
            name
        } else {
            &join.left.alias
        };
        let exists = if join.join_type == JoinType::Semi {
            "EXISTS"
        } else {
            "NOT EXISTS"
        };
        Ok(format!(
            "(SELECT * FROM {} WHERE {exists} (SELECT 1 FROM {} WHERE {})) AS {}",
            self.table_ref(&join.left, false)?,
            self.table_ref(&join.right, true)?,
            self.filter(condition)?,
            self.identifier(name)?
        ))
    }

    fn join(&mut self, join: &'q JoinRef) -> Written {
        let kind = match (join.ref_type, join.join_type) {
            (JoinRefType::Cross, _) => "CROSS JOIN",
            (_, JoinType::Inner) => "INNER JOIN",
            (_, JoinType::Left) => "LEFT JOIN",
            (_, JoinType::Right) => "RIGHT JOIN",
            (_, JoinType::Outer) => "FULL OUTER JOIN",
            _ => return unsupported("a kind of join"),
        };
        let natural = if join.ref_type == JoinRefType::Natural {
            "NATURAL "
        } else {
            ""
        };
        let can_be_lateral =
            join.ref_type == JoinRefType::Cross || matches!(join.join_type, JoinType::Inner | JoinType::Left);
        let left = self.table_ref(&join.left, false)?;
        let right = self.table_ref(&join.right, can_be_lateral)?;
        let condition = if let Some(condition) = &join.condition {
            format!(" ON {}", self.filter(condition)?)
        } else if !join.using_columns.is_empty() {
            self.check_shared_columns(join)?;
            format!(" USING ({})", self.identifiers(&join.using_columns)?)
        } else if join.ref_type == JoinRefType::Natural {
            self.check_shared_columns(join)?;
            String::new()
        } else if join.ref_type == JoinRefType::Regular {
            " ON TRUE".to_owned()
        } else {
            String::new()
        };
        Ok(format!("({left} {natural}{kind} {right}{condition})"))
    }

    /// The server compares the columns that `USING` and `NATURAL` join by as it has them.
    fn check_shared_columns(&mut self, join: &JoinRef) -> Result<(), Failure> {
        let mut sides = Vec::new();
        for table in [&join.left, &join.right] {
            let mut tables = ScopeTables::default();
            self.add_scope_tables(table, &mut tables)?;
            sides.push(tables);
        }
        for (side, other) in [(0, 1), (1, 0)] {
            let columns = sides[side].tables.iter().flat_map(|(_, table)| &table.columns);
            for column in columns.filter(|column| column.reading != Reading::PLAIN) {
                let name = column.name.as_bytes();
                let is_shared = if join.using_columns.is_empty() {
                    sides[other].has_others
                        || sides[other]
                            .tables
                            .iter()
                            .any(|(_, table)| table.column(name).is_some())
                } else {
                    join.using_columns
                        .iter()
                        .any(|shared| shared.eq_ignore_ascii_case(name))
                };
                if is_shared {
                    return unsupported("a join by a column that the server has other values for");
                }
            }
        }
        Ok(())
    }

    /// A list of rows. The server has other names for its columns.
    fn values(&mut self, table: &'q TableRef, list: &'q ExpressionListRef) -> Written {
        let width = list.values[0].len();
        let mut types = Vec::with_capacity(width);
        for column in 0..width {
            let mut common = None;
            for row in &list.values {
                let Some(value) = row.get(column) else {
                    return unsupported("rows of different lengths");
                };
                let ty = self.known_type(value)?;
                if common.as_ref().is_none_or(is_null) {
                    common = Some(ty);
                } else if common.as_ref() != Some(&ty) && !is_null(&ty) {
                    common = None;
                    break;
                }
            }
            types.push(common);
        }
        if types.iter().any(Option::is_none) {
            // DuckDB finds the common types.
            let mut select = roastedduck_ast::build::select_node();
            select.select_list = vec![roastedduck_ast::build::star()];
            select.from_table = Box::new(table.clone());
            let node =
                roastedduck_ast::build::query_node(roastedduck_ast::QueryNodeKind::Select(Box::new(select)));
            let Some(bound) = self.bound(node) else {
                return unsupported("cannot determine the types of a list of values");
            };
            types = bound.types.into_iter().map(Some).collect();
        }
        let mut rows = Vec::with_capacity(list.values.len());
        for row in &list.values {
            let mut values = Vec::with_capacity(width);
            for (value, ty) in row.iter().zip(&types) {
                values.push(match ty {
                    Some(ty) => self.converted(value, ty)?,
                    None => self.expression(value)?,
                });
            }
            rows.push(format!("({})", values.join(", ")));
        }
        let mut names = list.expected_names.clone();
        for index in names.len()..width {
            names.push(format!("col{index}").into());
        }
        let alias = if table.alias.is_empty() {
            VALUES_LIST.as_bytes()
        } else {
            &table.alias
        };
        Ok(format!(
            "(VALUES {}){}",
            rows.join(", "),
            self.alias(alias, &names)?
        ))
    }

    fn table_function(&mut self, table: &'q TableRef, function: &'q TableFunctionRef) -> Written {
        let ParsedExpressionKind::Function(call) = &function.function.kind else {
            return unsupported("a table function that is not called");
        };
        let name = call.function_name().to_ascii_lowercase();
        let name = text(&name)?;
        let arguments: Vec<_> = call.children().collect();
        let mut types = Vec::with_capacity(arguments.len());
        for argument in &arguments {
            types.push(self.known_type(argument)?);
        }
        let mut values = Vec::with_capacity(arguments.len());
        if types.iter().all(is_integer) {
            for argument in &arguments {
                values.push(cast_sql(&self.expression(argument)?, "BIGINT"));
            }
            if name == "range" {
                if values.len() == 1 {
                    values.insert(0, cast_sql("0", "BIGINT"));
                }
                // The end does not belong to a range.
                let step = arguments.get(2).map_or(Some(1), |step| constant_integer(step));
                values[1] += match step {
                    Some(1..) => " - 1",
                    Some(_) => " + 1",
                    None => return unsupported("range with a step that is not known"),
                };
            }
        } else if name == "generate_series"
            && let [start, end, step] = &*types
            && [start.id(), end.id(), step.id()] == [L::Timestamp, L::Timestamp, L::Interval]
        {
            for argument in &arguments {
                values.push(self.expression(argument)?);
            }
        } else {
            return unsupported("unsupported table function arguments");
        }
        let ordinality = if function.with_ordinality == OrdinalityType::WithOrdinality {
            " WITH ORDINALITY"
        } else {
            ""
        };
        let alias = if table.alias.is_empty() {
            name.as_bytes()
        } else {
            &table.alias
        };
        Ok(format!(
            "generate_series({}){ordinality}{}",
            values.join(", "),
            self.alias(alias, &function.column_name_alias)?
        ))
    }
}
