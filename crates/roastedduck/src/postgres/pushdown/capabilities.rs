//! What of a statement the server can run with the result that it has here
//! (`postgres_capabilities.cpp`). What also depends on types shows when it is written.
use roastedduck_ast::children::{Part, children};
use roastedduck_ast::{
    ExpressionType, FunctionArgument, FunctionExpression, JoinRef, JoinRefType, JoinType, OrderByNode,
    ParsedExpression, ParsedExpressionKind, StarExpression, SubqueryExpression, SubqueryType, TableRef,
    TableRefKind, WindowBoundary, WindowExcludeMode, WindowExpression,
};
use roastedduck_function::cast::ValueCast;
use roastedduck_planner::parsed_equality::parsed_equals;
use roastedduck_types::LogicalType;

use super::constants::{
    builtin_type, constant_integer, constant_string, constant_value, interval_literal, is_integer_from,
    is_position, supports_cast_to, supports_value,
};
use crate::postgres::version::Version;

pub(super) mod functions;
mod query;
mod statement;

/// Words that are functions without parentheses. They look like columns.
const VALUE_FUNCTIONS: [&str; 8] = [
    "current_time",
    "localtime",
    "current_user",
    "user",
    "session_user",
    "current_role",
    "current_catalog",
    "current_schema",
];

/// The properties of a server that decide what it can run.
#[derive(Clone, Copy, Debug)]
#[allow(clippy::struct_excessive_bools, reason = "they do not depend on each other")]
pub(in crate::postgres) struct Server {
    pub version: Version,
    /// Strings are ordered by their bytes, as they are here.
    pub binary_collation: bool,
    /// `lower` and `ILIKE` know more letters than those of ASCII.
    pub maps_unicode_case: bool,
    /// Strings are UTF-8, so that a statement can have any character.
    pub is_unicode: bool,
    pub read_only: bool,
    /// The writer says how strings are to be ordered. That can turn out to be impossible, so
    /// what cannot run here instead does not count on it.
    pub writer_orders: bool,
}

impl Server {
    pub(super) const fn orders_differently(&self) -> bool {
        !self.binary_collation && !self.writer_orders
    }

    /// Whether the server can run an expression, given that it can run its parts.
    pub(super) fn supports_expression(&self, expression: &ParsedExpression) -> bool {
        use ExpressionType as E;
        match &expression.kind {
            ParsedExpressionKind::Constant(constant) => {
                constant.value().is_ok_and(|value| supports_value(&value))
            }
            ParsedExpressionKind::Cast(cast) => {
                if cast.try_cast {
                    return false;
                }
                // A cast of a literal is computed here. That fails for a time zone's time
                // without an offset, which depends on the client's time zone.
                if matches!(cast.child.kind, ParsedExpressionKind::Constant(_)) {
                    return constant_value(expression).is_some_and(|value| supports_value(&value));
                }
                builtin_type(cast.target_type()).is_some_and(|target| supports_cast_to(&target))
            }
            ParsedExpressionKind::Function(function) => {
                interval_literal(expression).is_some() || self.supports_function(function)
            }
            ParsedExpressionKind::Window(window) => self.supports_window(window),
            ParsedExpressionKind::Comparison(_) => self.supports_comparison(expression.expression_type),
            ParsedExpressionKind::Between(_) => !self.orders_differently(),
            ParsedExpressionKind::Operator(_) => matches!(
                expression.expression_type,
                E::OperatorIsNull
                    | E::OperatorIsNotNull
                    | E::OperatorNot
                    | E::OperatorCoalesce
                    | E::OperatorNullif
                    | E::CompareIn
                    | E::CompareNotIn
                    | E::GroupingFunction
            ),
            ParsedExpressionKind::Subquery(subquery) => self.supports_subquery(subquery),
            // `COLUMNS(*)` looks like `ORDER BY ALL`; the query is asked which one it is.
            ParsedExpressionKind::Star(star) => {
                star.exclude_list.is_empty()
                    && star.replace_list.iter().next().is_none()
                    && star.rename_list.iter().next().is_none()
                    && star.expr.is_none()
            }
            ParsedExpressionKind::ColumnRef(column) => match &*column.column_names {
                [name] => !VALUE_FUNCTIONS
                    .iter()
                    .any(|function| name.eq_ignore_ascii_case(function.as_bytes())),
                names => names.len() <= 3,
            },
            // Where `DEFAULT` is not allowed, binding the query fails.
            ParsedExpressionKind::Case(_)
            | ParsedExpressionKind::Conjunction(_)
            | ParsedExpressionKind::Default => true,
            _ => false,
        }
    }

    fn supports_comparison(&self, comparison: ExpressionType) -> bool {
        use ExpressionType as E;
        match comparison {
            E::CompareEqual | E::CompareNotequal | E::CompareDistinctFrom | E::CompareNotDistinctFrom => true,
            E::CompareLessthan
            | E::CompareGreaterthan
            | E::CompareLessthanorequalto
            | E::CompareGreaterthanorequalto => !self.orders_differently(),
            _ => false,
        }
    }

    fn supports_subquery(&self, subquery: &SubqueryExpression) -> bool {
        match subquery.subquery_type {
            SubqueryType::Exists | SubqueryType::NotExists | SubqueryType::Scalar => true,
            SubqueryType::Any => {
                !matches!(
                    subquery.comparison_type,
                    ExpressionType::CompareDistinctFrom | ExpressionType::CompareNotDistinctFrom
                ) && self.supports_comparison(subquery.comparison_type)
            }
            SubqueryType::Invalid => false,
        }
    }

    fn supports_function(&self, function: &FunctionExpression) -> bool {
        let Some(name) = own_function_name(&function.qualified_name) else {
            return false;
        };
        let arguments: Vec<_> = function.children().collect();
        let orders = &function.order_bys.orders;
        // A name says which parameter an argument is for; those of the server have others.
        if function.export_state || function.arguments.iter().any(FunctionArgument::has_name) {
            return false;
        }
        let is_aggregate = functions::is_aggregate(&name) || functions::is_rewritten_aggregate(&name);
        if (function.filter.is_some() || !orders.is_empty()) && !is_aggregate {
            return false;
        }
        if !orders.is_empty()
            && (functions::is_rewritten_aggregate(&name) || !self.supports_orders(orders, None))
        {
            return false;
        }
        if function.distinct {
            if !functions::supports_distinct(&name) {
                return false;
            }
            // The server can only order distinct values by themselves.
            let orders_values = functions::is_array_agg(&name) || functions::is_string_agg(&name);
            let by_value = |order: &OrderByNode| {
                arguments
                    .first()
                    .is_some_and(|argument| parsed_equals(&order.expression, argument))
            };
            if orders_values && !orders.iter().all(by_value) {
                return false;
            }
        }
        functions::supports_argument_count(&name, arguments.len())
            && supports_arguments(&name, &arguments)
            && functions::supports(self, &name)
    }

    fn supports_window(&self, window: &WindowExpression) -> bool {
        use WindowBoundary as W;
        let Some(name) = own_function_name(&window.qualified_name) else {
            return false;
        };
        if window.ignore_nulls || window.distinct || !window.arg_orders.is_empty() {
            return false;
        }
        let mut since = if window.exclude_clause == WindowExcludeMode::NoOther {
            0
        } else {
            11
        };
        for boundary in [window.start, window.end] {
            match boundary {
                W::UnboundedPreceding
                | W::UnboundedFollowing
                | W::CurrentRowRange
                | W::CurrentRowRows
                | W::ExprPrecedingRows
                | W::ExprFollowingRows => {}
                W::CurrentRowGroups
                | W::ExprPrecedingGroups
                | W::ExprFollowingGroups
                | W::ExprPrecedingRange
                | W::ExprFollowingRange => since = 11,
                W::Invalid => return false,
            }
        }
        if self.version.before(since, 0) {
            return false;
        }
        let is_constant = |offset: &ParsedExpression| {
            constant_value(offset).is_some() || interval_literal(offset).is_some()
        };
        let offsets = [&window.start_expr, &window.end_expr];
        if !offsets.into_iter().flatten().all(|offset| is_constant(offset))
            || !self.supports_orders(&window.orders, None)
            || window.arguments.iter().any(FunctionArgument::has_name)
            || !functions::supports_argument_count(&name, window.arguments.len())
            || (window.filter_expr.is_some() && !functions::is_aggregate(&name))
        {
            return false;
        }
        let arguments: Vec<_> = window.children().collect();
        match &*name {
            "lead" | "lag" => match &*arguments {
                [_] => true,
                [_, offset] | [_, offset, _] => is_integer_from(offset, 0),
                _ => false,
            },
            "ntile" => matches!(&*arguments, [buckets] if is_integer_from(buckets, 1)),
            "nth_value" => matches!(&*arguments, [_, n] if is_integer_from(n, 1)),
            _ => {
                functions::is_window_function(&name)
                    || (functions::is_aggregate(&name)
                        && supports_arguments(&name, &arguments)
                        && functions::supports(self, &name))
            }
        }
    }

    /// Whether the server can order by these; `select_list` is that of the query whose result is
    /// ordered.
    fn supports_orders(&self, orders: &[OrderByNode], select_list: Option<&[ParsedExpression]>) -> bool {
        if orders.is_empty() {
            return true;
        }
        !self.orders_differently()
            && orders.iter().all(|order| match &order.expression.kind {
                // `ORDER BY ALL` is written as the positions of all columns, which have to be known.
                ParsedExpressionKind::Star(star) => {
                    let columns_are_known = select_list.is_some_and(|select_list| {
                        !select_list
                            .iter()
                            .any(|column| matches!(column.kind, ParsedExpressionKind::Star(_)))
                    });
                    orders.len() == 1 && is_plain_star(star) && columns_are_known
                }
                // Other literals are an error here, unless a setting allows them.
                ParsedExpressionKind::Constant(_) => constant_integer(&order.expression).is_some(),
                _ => true,
            })
    }
}

/// Whether the server has this kind of table, given that it can run its parts.
pub(super) fn supports_table(table: &TableRef) -> bool {
    if table.sample.is_some() {
        return false;
    }
    match &table.kind {
        TableRefKind::BaseTable(base) => base.at_clause.is_none(),
        TableRefKind::Join(join) => supports_join(join),
        TableRefKind::Subquery(_) | TableRefKind::Empty => true,
        TableRefKind::ExpressionList(list) => !list.values.is_empty(),
        TableRefKind::TableFunction(function) => {
            let ParsedExpressionKind::Function(call) = &function.function.kind else {
                return false;
            };
            let arguments: Vec<_> = call.children().collect();
            if arguments
                .iter()
                .any(|argument| matches!(argument.kind, ParsedExpressionKind::Subquery(_)))
                || call.arguments.iter().any(FunctionArgument::has_name)
            {
                return false;
            }
            match (own_function_name(&call.qualified_name).as_deref(), &*arguments) {
                (Some("generate_series"), [_, _] | [_, _, _]) | (Some("range"), [_] | [_, _]) => true,
                // The end does not belong to the range, so the step has to be known.
                (Some("range"), [_, _, step]) => constant_integer(step).is_some_and(|step| step != 0),
                _ => false,
            }
        }
        _ => false,
    }
}

fn supports_arguments(name: &str, arguments: &[&ParsedExpression]) -> bool {
    let count = arguments.len();
    let second = arguments.get(1);
    match name {
        // With a separator that is NULL the result is NULL here.
        _ if functions::is_string_agg(name) => match arguments {
            [_] => true,
            [_, separator] => constant_string(separator).is_some(),
            _ => false,
        },
        // A list of quantiles has a list of results.
        _ if functions::is_quantile(name) => {
            let quantile = second.and_then(|quantile| {
                let value = constant_value(quantile)?;
                value.try_cast(&LogicalType::DOUBLE).ok()?.as_f64()
            });
            count == 2 && quantile.is_some_and(|quantile| (0.0..=1.0).contains(&quantile))
        }
        _ if functions::is_arg_extreme(name) => count == 2,
        "count_if" | "countif" | "trunc" => count == 1,
        _ if functions::is_date_part(name) => count == 1,
        "~~" | "!~~" => count == 2,
        "date_part" | "datepart" | "date_trunc" | "datetrunc" => {
            count == 2 && constant_string(arguments[0]).is_some()
        }
        "date_diff" | "datediff" => count == 3 && constant_string(arguments[0]).is_some(),
        _ if functions::is_round(name) => match arguments {
            [_] => true,
            [_, precision] => is_position(precision),
            _ => false,
        },
        "count_star" => count == 0,
        "count" => count <= 1,
        // An offset below 0 counts from the end of the string here.
        "substring" | "substr" => {
            (2..=3).contains(&count) && arguments[1..].iter().all(|argument| is_integer_from(argument, 0))
        }
        _ => true,
    }
}

fn supports_join(join: &JoinRef) -> bool {
    if !join.duplicate_eliminated_columns.is_empty()
        || !matches!(
            join.ref_type,
            JoinRefType::Regular | JoinRefType::Natural | JoinRefType::Cross
        )
    {
        return false;
    }
    match join.join_type {
        JoinType::Inner | JoinType::Left | JoinType::Right | JoinType::Outer => true,
        // These are written as `EXISTS` for the rows of one table with a name.
        JoinType::Semi | JoinType::Anti => {
            let has_name = match &join.left.kind {
                TableRefKind::BaseTable(_) => true,
                TableRefKind::Subquery(_) => !join.left.alias.is_empty(),
                _ => false,
            };
            join.ref_type == JoinRefType::Regular
                && join.condition.is_some()
                && join.using_columns.is_empty()
                && has_name
        }
        _ => false,
    }
}

/// The name of a function, unless it is said where it is: then it is one of the server's own.
fn own_function_name(name: &roastedduck_ast::QualifiedName) -> Option<String> {
    let [name] = &*name.path else {
        return None;
    };
    std::str::from_utf8(name).ok().map(str::to_ascii_lowercase)
}

fn is_plain_star(star: &StarExpression) -> bool {
    star.relation_name.is_empty()
        && star.exclude_list.is_empty()
        && star.replace_list.iter().next().is_none()
        && star.rename_list.iter().next().is_none()
        && star.expr.is_none()
}

/// Whether there is a `COLUMNS(*)` in an expression.
fn has_columns_star(expression: &ParsedExpression) -> bool {
    if let ParsedExpressionKind::Star(star) = &expression.kind
        && star.columns
    {
        return true;
    }
    children(Part::Expression(expression))
        .into_iter()
        .any(|child| match child {
            Part::Expression(child) => has_columns_star(child),
            Part::Query(_) | Part::Table(_) => false,
        })
}
