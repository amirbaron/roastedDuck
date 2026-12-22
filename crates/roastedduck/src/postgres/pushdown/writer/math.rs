//! Numbers: operators, rounding, and functions that fail at the server where they are infinite
//! or not a number here.
use roastedduck_ast::ParsedExpression;
use roastedduck_function::cast::ValueCast;
use roastedduck_types::{LogicalType, LogicalTypeId as L};

use super::types::{
    cast_sql, double, has_same_text, is_exact, is_float, is_integer, is_null, is_number, is_timestamp,
    type_name,
};
use super::{Failure, Writer, Written, unsupported};
use crate::postgres::pushdown::constants::constant_value;
use crate::postgres::settings;

pub(super) const NAN: &str = "CAST('NaN' AS DOUBLE PRECISION)";
const INFINITY: &str = "CAST('Infinity' AS DOUBLE PRECISION)";
const NEGATIVE_INFINITY: &str = "CAST('-Infinity' AS DOUBLE PRECISION)";

/// The powers of ten that a double has exactly.
const MAX_EXACT_POWER: i64 = 22;

/// How long an expression can be that is written many times.
const MAX_REPEATED: usize = 200;

/// What is lost when a double is multiplied with `factor` and rounded to `product`, exactly
/// (Dekker's product).
fn product_error(sql: &str, factor: f64, product: &str) -> String {
    const SPLIT: f64 = 134_217_729.0;
    // Both are cut into halves, whose products are exact.
    let scaled = SPLIT * factor;
    let factor_high = scaled - (scaled - factor);
    let high = format!("({SPLIT} * {sql} - ({SPLIT} * {sql} - {sql}))");
    let low = format!("({sql} - {high})");
    let high_factor = double(&format!("'{factor_high:e}'"));
    let low_factor = double(&format!("'{:e}'", factor - factor_high));
    format!(
        "((({high} * {high_factor} - {product}) + {high} * {low_factor} + {low} * {high_factor}) + {low} * {low_factor})"
    )
}

/// Whether this is a number, and not 0.
fn is_divisor(expression: &ParsedExpression) -> bool {
    constant_value(expression)
        .filter(|value| is_number(value.logical_type()))
        .and_then(|value| value.try_cast(&LogicalType::DOUBLE).ok()?.as_f64())
        .is_some_and(|value| value != 0.0)
}

/// Whether numbers of two types make a FLOAT here. There, a REAL and a number of another type is a
/// DOUBLE.
fn is_single(types: &[LogicalType; 2]) -> bool {
    types.iter().any(|ty| ty.id() == L::Float) && types.iter().all(|ty| ty.id() != L::Double)
}

/// The day of a date, counted from 1970. Infinite dates have one, too.
fn day_number(sql: &str) -> String {
    format!(
        "(CASE {sql} WHEN 'infinity' THEN 2147483647 WHEN '-infinity' THEN -2147483647 \
         ELSE {sql} - DATE '1970-01-01' END)"
    )
}

/// Whether a double is `-0`.
fn is_negative_zero(sql: &str) -> String {
    format!("CAST({sql} AS TEXT) = '-0'")
}

impl<'q> Writer<'q> {
    /// `+`, `-`, `*`, `/`, `%` and `||`.
    pub(super) fn operator(&mut self, name: &str, operands: &[&'q ParsedExpression]) -> Written {
        match *operands {
            [operand] => {
                let ty = self.known_type(operand)?;
                if !is_number(&ty) && ty.id() != L::Interval {
                    return unsupported(format!("unsupported operand of {name}"));
                }
                Ok(format!("({name}{})", self.expression(operand)?))
            }
            [left, right] => {
                let types = [self.known_type(left)?, self.known_type(right)?];
                match name {
                    "/" if types.iter().all(is_number) => {
                        if !is_single(&types) {
                            return self.division(left, right, None);
                        }
                        let sql = self.division(left, right, Some(&LogicalType::FLOAT))?;
                        Ok(cast_sql(&sql, "REAL"))
                    }
                    "%" if types.iter().all(is_exact) && self.has_default_math() => Ok(format!(
                        "({} % {})",
                        self.expression(left)?,
                        self.expression(right)?
                    )),
                    "||" => {
                        let is_string = types.iter().any(|ty| ty.id() == L::Varchar);
                        if !is_string || !types.iter().all(|ty| has_same_text(ty, false)) {
                            return unsupported("unsupported concatenation");
                        }
                        Ok(format!(
                            "({} || {})",
                            self.expression(left)?,
                            self.expression(right)?
                        ))
                    }
                    "+" | "-" | "*" => self.arithmetic(name, [left, right], &types),
                    _ => unsupported(format!("unsupported operands of {name}")),
                }
            }
            _ => unsupported(format!("unsupported operator {name}")),
        }
    }

    fn arithmetic(
        &mut self,
        name: &str,
        operands: [&'q ParsedExpression; 2],
        types: &[LogicalType; 2],
    ) -> Written {
        let [left, right] = types;
        if types.iter().all(|ty| is_number(ty) || is_null(ty)) {
            let is_single = is_single(types);
            let mut written = [String::new(), String::new()];
            for (sql, operand) in written.iter_mut().zip(operands) {
                *sql = if is_single {
                    self.converted(operand, &LogicalType::FLOAT)?
                } else {
                    self.expression(operand)?
                };
            }
            return Ok(format!("({} {name} {})", written[0], written[1]));
        }
        let mut written = [self.expression(operands[0])?, self.expression(operands[1])?];
        let is_supported = match (left.id(), right.id()) {
            // Days are an INTEGER there.
            (L::Date, _) if is_integer(right) && name != "*" => {
                written[1] = day_count(std::mem::take(&mut written[1]), right);
                true
            }
            (_, L::Date) if is_integer(left) && name == "+" => {
                written[0] = day_count(std::mem::take(&mut written[0]), left);
                true
            }
            (L::Interval, L::Interval) => name != "*",
            (_, L::Interval) if is_timestamp(left) || left.id() == L::Time => name != "*",
            (L::Interval, _) if is_timestamp(right) || right.id() == L::Time => name == "+",
            (L::Interval, _) if is_integer(right) => name == "*",
            (_, L::Interval) if is_integer(left) => name == "*",
            (L::Date, L::Date) if name == "-" => {
                let [a, b] = &written;
                return Ok(format!(
                    "(CASE WHEN isfinite({a}) AND isfinite({b}) THEN {a} - {b} \
                     ELSE CAST({} AS BIGINT) - {} END)",
                    day_number(a),
                    day_number(b)
                ));
            }
            (L::Date | L::Timestamp, L::Date | L::Timestamp) if name == "-" => {
                let [a, b] = &written;
                // What is between infinite dates is an error here, and none there since 17.
                return Ok(format!(
                    "(CASE WHEN isfinite({a}) AND isfinite({b}) THEN {a} - {b} \
                     ELSE CAST(CAST({a} AS TEXT) || CAST({b} AS TEXT) AS INTERVAL) END)"
                ));
            }
            (L::Date, L::Time) | (L::Time, L::Date) => name == "+",
            _ => false,
        };
        if !is_supported {
            return unsupported(format!("unsupported operands of {name}"));
        }
        Ok(format!("({} {name} {})", written[0], written[1]))
    }

    fn has_default_math(&self) -> bool {
        let client = &self.context.function_client;
        settings::flag(client, "ieee_floating_point_ops", true)
            && settings::flag(client, "error_on_division_by_zero", true)
    }

    /// A division has a DOUBLE as its result, which is infinite for a divisor of 0. The server
    /// divides integers without a rest, and fails for a 0. The operands become an `operand` first.
    fn division(
        &mut self,
        left: &'q ParsedExpression,
        right: &'q ParsedExpression,
        operand: Option<&LogicalType>,
    ) -> Written {
        if !self.has_default_math() {
            return unsupported("non-default division semantics");
        }
        if is_divisor(right) && operand.is_none() {
            return Ok(format!(
                "({} / {})",
                double(&self.expression(left)?),
                self.expression(right)?
            ));
        }
        let mut write = |side: &'q ParsedExpression| {
            let sql = match operand {
                Some(ty) => self.converted(side, ty)?,
                None => self.expression(side)?,
            };
            Ok::<_, Failure>(double(&sql))
        };
        let x = write(left)?;
        let y = write(right)?;
        if is_divisor(right) {
            return Ok(format!("({x} / {y})"));
        }
        let is_negative = if is_float(&self.known_type(right)?) {
            format!("({x} < 0) <> ({})", is_negative_zero(&y))
        } else {
            format!("{x} < 0")
        };
        // `NaN` equals itself there.
        Ok(format!(
            "(CASE WHEN {y} = 0 THEN (CASE WHEN {x} = 'NaN' OR {x} = 0 THEN {NAN} \
             WHEN {is_negative} THEN {NEGATIVE_INFINITY} WHEN {x} IS NOT NULL THEN {INFINITY} END) ELSE {x} / {y} END)"
        ))
    }

    pub(super) fn round(&mut self, arguments: &[&'q ParsedExpression], half_even: bool) -> Written {
        let ty = self.known_type(arguments[0])?;
        let precision = match arguments.get(1) {
            None => 0,
            Some(precision) => {
                match constant_value(precision).and_then(|value| i64::try_from(value.as_i128()?).ok()) {
                    Some(precision) => precision,
                    None => return unsupported("unsupported precision"),
                }
            }
        };
        let sql = self.expression(arguments[0])?;
        if is_integer(&ty) {
            if precision >= 0 {
                return Ok(sql);
            }
            if half_even {
                return unsupported("unsupported round_even argument");
            }
            // As a `NUMERIC` it is rounded away from 0, as it is here.
            return Ok(cast_sql(&format!("round({sql}, {precision})"), &type_name(&ty)?));
        }
        if ty.id() == L::Decimal && !half_even {
            return Ok(format!("round({sql}, {precision})"));
        }
        if ty.id() != L::Double || !(-MAX_EXACT_POWER..=MAX_EXACT_POWER).contains(&precision) {
            return unsupported("unsupported round argument");
        }
        // Here a double is multiplied, rounded away from 0, and divided. The server rounds one to
        // the next even number.
        let factor = format!("CAST('1e{}' AS DOUBLE PRECISION)", precision.abs());
        let (scale, unscale) = if precision > 0 { ('*', '/') } else { ('/', '*') };
        let scaled = if precision == 0 {
            sql.clone()
        } else {
            format!("({sql} {scale} {factor})")
        };
        let nearest = if half_even {
            format!("round({scaled})")
        } else {
            format!(
                "(CASE WHEN abs({scaled} - trunc({scaled})) >= 0.5 THEN trunc({scaled}) + sign({scaled}) \
                 ELSE trunc({scaled}) END)"
            )
        };
        let rounded = if precision > 0 {
            if sql.len() > MAX_REPEATED {
                return unsupported("round of a long expression");
            }
            // The product of 2.675 and 100 is 267.5, and less than that if it is not rounded.
            let error = product_error(&sql, 10_f64.powi(precision as i32), &scaled);
            format!(
                "(CASE WHEN abs({scaled} - trunc({scaled})) = 0.5 AND {error} <> 0 \
                 THEN (CASE WHEN {error} < 0 THEN floor({scaled}) ELSE ceil({scaled}) END) ELSE {nearest} END)"
            )
        } else {
            nearest
        };
        Ok(if precision == 0 {
            rounded
        } else {
            format!("({rounded} {unscale} {factor})")
        })
    }

    /// Functions of doubles.
    pub(super) fn double_function(&mut self, name: &str, arguments: &[&'q ParsedExpression]) -> Written {
        self.require(name, arguments, |ty| is_number(ty) || is_null(ty))?;
        if !self.has_default_math() {
            return unsupported(format!("non-default semantics of {name}"));
        }
        let mut values = Vec::new();
        for argument in arguments {
            values.push(double(&self.expression(argument)?));
        }
        Ok(match (name, &*values) {
            ("sqrt", [x]) => format!("(CASE WHEN {x} < 0 THEN {NAN} ELSE sqrt({x}) END)"),
            ("ln" | "log" | "log10", [x]) => {
                let function = if name == "ln" { "ln" } else { "log" };
                format!(
                    "(CASE WHEN {x} = 0 THEN {NEGATIVE_INFINITY} WHEN {x} < 0 THEN {NAN} ELSE {function}({x}) END)"
                )
            }
            // Beyond these the result is 0 or infinite, which are errors there.
            ("exp", [x]) => format!(
                "(CASE WHEN {x} < -745.2 THEN CAST(0 AS DOUBLE PRECISION) \
                 WHEN {x} > 709.79 AND {x} <> 'NaN' THEN {INFINITY} ELSE exp({x}) END)"
            ),
            ("pow" | "power" | "^" | "**", [x, y]) => {
                let is_fraction = format!("{y} <> trunc({y})");
                format!(
                    "(CASE WHEN {x} = 0 AND {y} < 0 THEN (CASE WHEN {} AND {y} = trunc({y}) \
                     AND {y} / 2 <> trunc({y} / 2) THEN {NEGATIVE_INFINITY} ELSE {INFINITY} END) \
                     WHEN {x} = '-Infinity' AND {is_fraction} THEN \
                     (CASE WHEN {y} > 0 THEN {INFINITY} ELSE CAST(0 AS DOUBLE PRECISION) END) \
                     WHEN {x} < 0 AND {is_fraction} THEN {NAN} ELSE power({x}, {y}) END)",
                    is_negative_zero(x)
                )
            }
            _ => return unsupported(format!("unsupported {name}")),
        })
    }

    /// `sign`, which is a small integer here, and functions that are not a number for infinite
    /// arguments here and fail there.
    pub(super) fn sign_or_wave(&mut self, name: &str, argument: &'q ParsedExpression) -> Written {
        let ty = self.known_type(argument)?;
        let x = self.expression(argument)?;
        if name == "sign" {
            let sign = if is_float(&ty) {
                format!("CASE WHEN {x} = 'NaN' THEN 0 ELSE sign({x}) END")
            } else {
                format!("sign({x})")
            };
            return Ok(cast_sql(&sign, "SMALLINT"));
        }
        if !is_float(&ty) {
            return Ok(format!("{name}({x})"));
        }
        Ok(format!(
            "(CASE WHEN abs({x}) = 'Infinity' THEN {NAN} ELSE {name}({x}) END)"
        ))
    }

    /// `isnan`, `isinf` and `isfinite`.
    pub(super) fn is_special(&mut self, name: &str, argument: &'q ParsedExpression) -> Written {
        let ty = self.known_type(argument)?;
        let x = self.expression(argument)?;
        if is_float(&ty) {
            let is_nan = format!("({x} = 'NaN')");
            let is_infinite = format!("(abs({x}) = 'Infinity')");
            return Ok(match name {
                "isnan" => is_nan,
                "isinf" => is_infinite,
                _ => format!("(NOT ({is_nan} OR {is_infinite}))"),
            });
        }
        match name {
            "isfinite" if is_timestamp(&ty) => Ok(format!("isfinite({x})")),
            "isinf" if is_timestamp(&ty) => Ok(format!("(NOT isfinite({x}))")),
            _ => unsupported(format!("unsupported argument for {name}")),
        }
    }

    /// An argument that has to be an INTEGER there.
    pub(super) fn integer_argument(&mut self, name: &str, argument: &'q ParsedExpression) -> Written {
        if let Some(value) = constant_value(argument) {
            return match value.try_cast(&LogicalType::INTEGER) {
                Ok(value) => self.constant(&value),
                Err(_) => unsupported("argument out of range"),
            };
        }
        let ty = self.known_type(argument)?;
        if !is_integer(&ty) {
            return unsupported(format!("unsupported argument type for {name}"));
        }
        let sql = self.expression(argument)?;
        Ok(if ty.id() == L::Integer {
            sql
        } else {
            cast_sql(&sql, "INTEGER")
        })
    }
}

fn day_count(sql: String, ty: &LogicalType) -> String {
    if matches!(ty.id(), L::Integer | L::SmallInt) {
        sql
    } else {
        cast_sql(&sql, "INTEGER")
    }
}
