//! Aggregate functions.
use roastedduck_ast::{FunctionExpression, OrderByNode, ParsedExpression};
use roastedduck_types::{LogicalType, LogicalTypeId as L};

use super::comparison::StringOrder;
use super::math::NAN;
use super::types::{cast_sql, double, is_exact, is_float, is_integer, is_null, is_number};
use super::{Writer, Written, unsupported};
use crate::postgres::pushdown::capabilities::functions;
use crate::postgres::pushdown::constants::constant_value;

/// Whether an array of the server with elements of this type is read as a list of them.
fn is_array_element(ty: &LogicalType) -> bool {
    matches!(
        ty.id(),
        L::Boolean
            | L::SmallInt
            | L::Integer
            | L::BigInt
            | L::Float
            | L::Double
            | L::Decimal
            | L::Varchar
            | L::Date
            | L::Time
            | L::Timestamp
            | L::TimestampTz
            | L::Uuid
    )
}

fn has_extremes(ty: &LogicalType) -> bool {
    is_number(ty)
        || matches!(
            ty.id(),
            L::Varchar
                | L::Date
                | L::Time
                | L::Timestamp
                | L::TimestampTz
                | L::Interval
                | L::Enum
                | L::Boolean
        )
}

/// A call of an aggregate and what follows it: a filter, or a window.
struct Call<'a> {
    distinct: &'a str,
    order_by: &'a str,
    suffix: &'a str,
}

impl Call<'_> {
    fn write(&self, name: &str, arguments: &str) -> String {
        format!(
            "{name}({}{arguments}{}){}",
            self.distinct, self.order_by, self.suffix
        )
    }
}

impl<'q> Writer<'q> {
    pub(super) fn aggregate(
        &mut self,
        name: &str,
        arguments: &[&'q ParsedExpression],
        function: &'q FunctionExpression,
    ) -> Written {
        let mut filters = Vec::new();
        if let Some(filter) = &function.filter {
            filters.push(self.filter(filter)?);
        }
        if let ([value, by], true) = (arguments, functions::is_arg_extreme(name)) {
            return self.arg_extreme(name, value, by, filters);
        }
        let suffix = match filters.first() {
            Some(filter) => format!(" FILTER (WHERE {filter})"),
            None => String::new(),
        };
        if functions::is_quantile(name) || name == "median" {
            return self.quantile(name, arguments, &suffix);
        }
        let order_by = self.aggregate_order(&function.order_bys.orders, function.distinct)?;
        self.aggregate_call(name, arguments, function.distinct, &order_by, &suffix)
    }

    /// `suffix` stands behind each call: a filter, or a window.
    pub(super) fn aggregate_call(
        &mut self,
        name: &str,
        arguments: &[&'q ParsedExpression],
        distinct: bool,
        order_by: &str,
        suffix: &str,
    ) -> Written {
        let call = Call {
            distinct: if distinct { "DISTINCT " } else { "" },
            order_by,
            suffix,
        };
        let &[argument, ..] = arguments else {
            return Ok(call.write("count", "*"));
        };
        if matches!(name, "count_if" | "countif") {
            let condition = self.filter(argument)?;
            let count = call.write("count", &format!("CASE WHEN {condition} THEN 1 END"));
            // It is NULL, and not 0, without any value.
            let values = call.write("count", &condition);
            return Ok(format!("CASE WHEN {values} > 0 THEN {count} END"));
        }
        let ty = self.known_type(argument)?;
        let check = |is_supported: bool| {
            if is_supported {
                Ok(())
            } else {
                unsupported(format!("unsupported argument type for {name}"))
            }
        };
        match name {
            "count" | "any_value" => Ok(call.write(name, &self.typed(argument)?)),
            "min" | "max" => {
                check(has_extremes(&ty))?;
                let sql = self.typed(argument)?;
                if ty.id() == L::Boolean {
                    // False comes before true.
                    let name = if name == "min" { "bool_and" } else { "bool_or" };
                    return Ok(call.write(name, &sql));
                }
                Ok(call.write(name, &self.ordered(sql, &ty)?))
            }
            "sum" => {
                check(is_number(&ty) || ty.id() == L::Interval)?;
                let sql = self.expression(argument)?;
                Ok(call.write(name, &if ty.id() == L::Float { double(&sql) } else { sql }))
            }
            "avg" => {
                check(is_number(&ty))?;
                self.average(argument, &ty, &call)
            }
            "bool_and" | "bool_or" => {
                check(ty.id() == L::Boolean)?;
                Ok(call.write(name, &self.expression(argument)?))
            }
            "bit_and" | "bit_or" | "bit_xor" => {
                check(matches!(ty.id(), L::SmallInt | L::Integer | L::BigInt))?;
                Ok(call.write(name, &self.expression(argument)?))
            }
            "string_agg" | "group_concat" | "listagg" => {
                check(ty.id() == L::Varchar)?;
                let text = self.expression(argument)?;
                let separator = match arguments.get(1) {
                    Some(separator) => self.expression(separator)?,
                    None => "','".into(),
                };
                Ok(call.write("string_agg", &format!("{text}, {separator}")))
            }
            "array_agg" | "list" => {
                check(is_array_element(&ty))?;
                Ok(call.write("array_agg", &self.typed(argument)?))
            }
            "stddev" | "stddev_pop" | "stddev_samp" if is_exact(&ty) => {
                // The root of a large exact number loses digits there.
                let variance = if name == "stddev_pop" {
                    "var_pop"
                } else {
                    "var_samp"
                };
                let variance = call.write(variance, &self.expression(argument)?);
                Ok(format!("sqrt({})", double(&variance)))
            }
            _ => {
                self.require(name, arguments, is_number)?;
                let arguments = self.list(arguments.iter().copied())?;
                let value = call.write(name, &arguments);
                Ok(match name {
                    // It is NULL there if all values are the same.
                    "corr" | "regr_slope" => {
                        let count = call.write("regr_count", &arguments);
                        format!("COALESCE({value}, CASE WHEN {count} > 0 THEN {NAN} END)")
                    }
                    _ => value,
                })
            }
        }
    }

    /// An argument that can have any type. The server has to know that of a constant.
    fn typed(&mut self, argument: &'q ParsedExpression) -> Written {
        let sql = self.expression(argument)?;
        Ok(
            match constant_value(argument).map(|value| value.logical_type().id()) {
                Some(L::Varchar) => cast_sql(&sql, "TEXT"),
                Some(L::SqlNull) => cast_sql(&sql, "INTEGER"),
                _ => sql,
            },
        )
    }

    /// The server rounds the average of exact numbers to about 16 digits before it becomes a
    /// double. Here the sum and the count are doubles, which are then divided.
    fn average(&mut self, argument: &'q ParsedExpression, ty: &LogicalType, call: &Call<'_>) -> Written {
        let sql = self.expression(argument)?;
        let scale = if is_integer(ty) {
            0
        } else if let Some((_, scale)) = ty.decimal_properties() {
            scale
        } else {
            return Ok(call.write("avg", &sql));
        };
        let sum = call.write("sum", &sql);
        let count = call.write("count", &sql);
        if scale == 0 {
            return Ok(format!("({} / {count})", double(&sum)));
        }
        Ok(format!(
            "({} / ({count} * CAST('1e{scale}' AS DOUBLE PRECISION)))",
            double(&format!("{sum} * {}", 10_u128.pow(scale.into())))
        ))
    }

    fn aggregate_order(&mut self, orders: &'q [OrderByNode], distinct: bool) -> Written {
        if orders.is_empty() {
            return Ok(String::new());
        }
        if distinct && !self.binary_collation {
            // Distinct values are ordered by themselves, without a collation.
            for order in orders {
                if StringOrder::of(&self.known_type(&order.expression)?) != StringOrder::None {
                    return unsupported("the string ordering of the database differs from DuckDB's");
                }
            }
        }
        Ok(format!(" ORDER BY {}", self.order_list(orders)?))
    }

    fn quantile(&mut self, name: &str, arguments: &[&'q ParsedExpression], suffix: &str) -> Written {
        let ty = self.known_type(arguments[0])?;
        if is_null(&ty) {
            return unsupported("unsupported quantile argument");
        }
        // The server only looks for values between two doubles.
        let is_double = is_number(&ty) && ty.id() != L::Decimal;
        let is_continuous = matches!(name, "quantile_cont" | "median");
        if is_continuous && !is_double && !(name == "median" && ty.id() == L::Varchar) {
            return unsupported("unsupported quantile argument");
        }
        let quantile = match arguments.get(1) {
            Some(quantile) => self.expression(quantile)?,
            None => "0.5".into(),
        };
        let sql = self.ordered_expression(arguments[0])?;
        let call = |function: &str| format!("{function}({quantile}) WITHIN GROUP (ORDER BY {sql}){suffix}");
        if !is_continuous || !is_double {
            return Ok(call("percentile_disc"));
        }
        let value = call("percentile_cont");
        if !is_float(&ty) {
            return Ok(value);
        }
        // Between two values that are infinite is none for the server.
        let nearest = call("percentile_disc");
        Ok(format!(
            "(CASE WHEN abs({nearest}) = 'Infinity' THEN {nearest} ELSE {value} END)"
        ))
    }

    /// The value of the row where another is the least or greatest.
    fn arg_extreme(
        &mut self,
        name: &str,
        value: &'q ParsedExpression,
        by: &'q ParsedExpression,
        mut filters: Vec<String>,
    ) -> Written {
        self.require(name, &[value], is_array_element)?;
        let direction = if name.contains("max") { "DESC" } else { "ASC" };
        let value = self.expression(value)?;
        let order = self.ordered_expression(by)?;
        // Rows with a NULL do not count.
        filters.push(format!("({value} IS NOT NULL)"));
        filters.push(format!("({} IS NOT NULL)", self.expression(by)?));
        Ok(format!(
            "(array_agg({value} ORDER BY {order} {direction}) FILTER (WHERE {}))[1]",
            filters.join(" AND ")
        ))
    }
}
