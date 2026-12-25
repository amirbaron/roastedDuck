//! Functions of the server that do the same as those here.
use roastedduck_ast::{FunctionExpression, ParsedExpression};
use roastedduck_types::{LogicalType, LogicalTypeId as L};

use super::dates::{date_part, part_function};
use super::types::{cast_sql, double, has_same_text, is_integer, is_null, is_number, is_string};
use super::{Writer, Written, unsupported};
use crate::postgres::pushdown::capabilities::functions;
use crate::postgres::pushdown::constants::constant_string;

/// What `trim` takes away without a list of characters: all spaces of Unicode, and none of the
/// other white space.
const SPACES: &str = "' \u{a0}\u{1680}\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200a}\u{202f}\u{205f}\u{3000}'";

/// The index of the first argument that is a number, for string functions that have one. The
/// server has these numbers as INTEGER.
fn first_number(name: &str) -> Option<usize> {
    matches!(
        name,
        "left" | "right" | "lpad" | "rpad" | "repeat" | "substring" | "substr"
    )
    .then_some(1)
}

fn string_or_null(ty: &LogicalType) -> bool {
    is_string(ty)
}

fn integer_or_null(ty: &LogicalType) -> bool {
    is_integer(ty) || is_null(ty)
}

fn number_or_null(ty: &LogicalType) -> bool {
    is_number(ty) || is_null(ty)
}

impl<'q> Writer<'q> {
    /// A call of a function or an operator.
    pub(super) fn function(
        &mut self,
        call: &'q ParsedExpression,
        function: &'q FunctionExpression,
    ) -> Written {
        let name = function.function_name().to_ascii_lowercase();
        let name = super::text(&name)?;
        let arguments: Vec<_> = function.children().collect();
        if functions::is_aggregate(name) || functions::is_rewritten_aggregate(name) {
            return self.aggregate(name, &arguments, function);
        }
        self.scalar(call, name, &arguments)
    }

    fn scalar(
        &mut self,
        call: &'q ParsedExpression,
        name: &str,
        arguments: &[&'q ParsedExpression],
    ) -> Written {
        if let Some(part) = part_function(name)
            && let [argument] = arguments
        {
            return self.part_of_date(part, argument);
        }
        match (name, arguments) {
            ("+" | "-" | "*", [_, _]) => {
                let sql = self.operator(name, arguments)?;
                // The server adds a constant to a SMALLINT as INTEGER, where nothing overflows.
                let is_small = self.known_type(call)?.id() == L::SmallInt;
                Ok(if is_small { cast_sql(&sql, "SMALLINT") } else { sql })
            }
            ("+" | "-" | "*" | "/" | "%" | "||", _) => self.operator(name, arguments),
            // There, a backslash is an escape character unless the statement says that there is
            // none.
            ("~~" | "!~~" | "~~*" | "!~~*", [text, pattern]) => {
                let operator = match name {
                    "~~" => "LIKE",
                    "!~~" => "NOT LIKE",
                    "~~*" => "ILIKE",
                    _ => "NOT ILIKE",
                };
                let text = self.string_operand(text)?;
                let pattern = self.string_operand(pattern)?;
                Ok(format!("({text} {operator} {pattern} ESCAPE '')"))
            }
            ("coalesce" | "ifnull", _) => self.coalesce(call, arguments),
            ("nullif", [left, right]) => self.null_if(left, right),
            ("greatest" | "least", _) => {
                let ty = self.known_type(call)?;
                if ty.id() == L::Interval {
                    // Of a month and 30 days, which are equal, the result here is always 30 days.
                    return unsupported(format!("unsupported argument type for {name}"));
                }
                let mut values = Vec::new();
                for argument in arguments {
                    let value = self.converted(argument, &ty)?;
                    values.push(self.ordered(value, &ty)?);
                }
                Ok(format!("{name}({})", values.join(", ")))
            }
            ("grouping" | "grouping_id", _) => {
                Ok(format!("grouping({})", self.list(arguments.iter().copied())?))
            }
            ("round", _) => self.round(arguments, false),
            ("round_even" | "roundbankers", _) => self.round(arguments, true),
            ("sqrt" | "ln" | "log" | "log10" | "exp" | "pow" | "power" | "^" | "**", _) => {
                self.double_function(name, arguments)
            }
            ("isnan" | "isinf" | "isfinite", [argument]) => self.is_special(name, argument),
            ("date_part" | "datepart", [part, argument]) => {
                match constant_string(part).and_then(|part| date_part(&part)) {
                    Some(part) => self.part_of_date(part, argument),
                    None => unsupported("unsupported date part"),
                }
            }
            ("date_diff" | "datediff", [part, start, end]) => {
                match constant_string(part).and_then(|part| date_part(&part)) {
                    Some(part) => self.date_diff(part, start, end),
                    None => unsupported("unsupported date_diff part"),
                }
            }
            ("date_trunc" | "datetrunc", [part, argument]) => {
                match constant_string(part).and_then(|part| date_part(&part)) {
                    Some(part) => self.date_trunc(part, argument),
                    None => unsupported("unsupported date_trunc"),
                }
            }
            ("last_day", [argument]) => self.last_day(argument),
            ("make_date", _) => self.make_date(arguments),
            ("epoch_ms", [argument]) => self.epoch_ms(argument),
            ("to_timestamp", [argument]) => {
                self.require(name, arguments, number_or_null)?;
                Ok(format!("to_timestamp({})", double(&self.expression(argument)?)))
            }
            ("&" | "|" | "~", _) => self.number_function(name, arguments),
            _ if functions::is_math(name) => self.number_function(name, arguments),
            _ => self.string_function(name, arguments),
        }
    }

    fn number_function(&mut self, name: &str, arguments: &[&'q ParsedExpression]) -> Written {
        let takes_integers = functions::is_common_divisor(name) || matches!(name, "xor" | "&" | "|" | "~");
        self.require(
            name,
            arguments,
            if takes_integers {
                integer_or_null
            } else {
                number_or_null
            },
        )?;
        // The server makes a double of an integer.
        if matches!(name, "trunc" | "ceil" | "ceiling" | "floor")
            && let [argument] = arguments
            && self.infer(argument)?.as_ref().is_some_and(is_integer)
        {
            return self.expression(argument);
        }
        if functions::is_common_divisor(name) {
            let mut values = Vec::new();
            for argument in arguments {
                values.push(cast_sql(&self.expression(argument)?, "BIGINT"));
            }
            let function = if matches!(name, "gcd" | "greatest_common_divisor") {
                "gcd"
            } else {
                "lcm"
            };
            return Ok(format!("{function}({})", values.join(", ")));
        }
        if let ("sign" | "sin" | "cos" | "tan", [argument]) = (name, arguments) {
            return self.sign_or_wave(name, argument);
        }
        let values = self.list(arguments.iter().copied())?;
        Ok(match (name, arguments) {
            ("~", [_]) => format!("(~{values})"),
            ("xor" | "&" | "|", [left, right]) => {
                let operator = if name == "xor" { "#" } else { name };
                format!(
                    "({} {operator} {})",
                    self.expression(left)?,
                    self.expression(right)?
                )
            }
            _ => format!("{name}({values})"),
        })
    }

    fn string_function(&mut self, name: &str, arguments: &[&'q ParsedExpression]) -> Written {
        match (name, arguments) {
            ("length" | "len" | "char_length" | "character_length", [argument]) => {
                let ty = self.known_type(argument)?;
                let sql = self.expression(argument)?;
                return match ty.id() {
                    L::Varchar => Ok(format!("length({sql})")),
                    // The elements of lists in a list would be counted, too.
                    L::List if ty.child_type().is_some_and(|child| child.id() != L::List) => {
                        Ok(format!("cardinality({sql})"))
                    }
                    _ => unsupported("unsupported length function argument"),
                };
            }
            ("strlen" | "octet_length", [argument]) => {
                self.require(name, arguments, |ty| matches!(ty.id(), L::Varchar | L::Blob))?;
                return Ok(format!("octet_length({})", self.expression(argument)?));
            }
            ("concat" | "concat_ws", _) => {
                self.require(name, arguments, |ty| has_same_text(ty, false))?;
                return Ok(format!("{name}({})", self.list(arguments.iter().copied())?));
            }
            ("chr", [argument]) => {
                self.require(name, arguments, integer_or_null)?;
                return Ok(format!(
                    "chr({})",
                    cast_sql(&self.expression(argument)?, "INTEGER")
                ));
            }
            ("sha256", [argument]) => {
                let ty = self.known_type(argument)?;
                let sql = self.expression(argument)?;
                return match ty.id() {
                    L::Varchar => Ok(format!("encode(sha256(convert_to({sql}, 'UTF8')), 'hex')")),
                    L::Blob => Ok(format!("encode(sha256({sql}), 'hex')")),
                    _ => unsupported("unsupported sha256 argument"),
                };
            }
            _ => {}
        }
        if let Some(first) = first_number(name) {
            return self.string_function_with_numbers(name, arguments, first);
        }
        self.require(name, arguments, string_or_null)?;
        let mut values = Vec::new();
        for argument in arguments {
            values.push(self.expression(argument)?);
        }
        Ok(match (name, &*values) {
            ("lower" | "lcase", [text]) => format!("lower({text})"),
            ("contains", [text, part]) => format!("(strpos({text}, {part}) > 0)"),
            ("ends_with" | "suffix", [text, end]) => format!("(right({text}, length({end})) = {end})"),
            ("starts_with" | "prefix" | "^@", [text, start]) => {
                if self.catalog.version.before(11, 0) {
                    format!("(strpos({text}, {start}) = 1)")
                } else {
                    format!("starts_with({text}, {start})")
                }
            }
            // An empty string has the code point -1 here, and 0 there.
            ("unicode", [text]) => format!("(CASE WHEN {text} = '' THEN -1 ELSE ascii({text}) END)"),
            ("trim", [text]) => format!("btrim({text}, {SPACES})"),
            ("ltrim" | "rtrim", [text]) => format!("{name}({text}, {SPACES})"),
            ("trim", [text, characters]) => format!("btrim({text}, {characters})"),
            ("instr" | "position" | "strpos", [text, part]) => format!("strpos({text}, {part})"),
            ("ltrim" | "rtrim" | "replace" | "md5" | "ascii" | "translate" | "bit_length", _) => {
                format!("{name}({})", values.join(", "))
            }
            _ => return unsupported(format!("unsupported function {name}")),
        })
    }

    fn string_function_with_numbers(
        &mut self,
        name: &str,
        arguments: &[&'q ParsedExpression],
        first: usize,
    ) -> Written {
        // The third argument of these is a string again.
        let numbers = if matches!(name, "lpad" | "rpad") {
            first..first + 1
        } else {
            first..arguments.len()
        };
        if let [_, _, fill] = arguments
            && !numbers.contains(&2)
            && constant_string(fill).is_none_or(|fill| fill.is_empty())
        {
            // An empty string to fill with is an error here.
            return unsupported("unsupported padding");
        }
        let mut values = Vec::new();
        for (index, argument) in arguments.iter().enumerate() {
            values.push(if numbers.contains(&index) {
                self.integer_argument(name, argument)?
            } else {
                self.require(name, &[*argument], string_or_null)?;
                self.expression(argument)?
            });
        }
        let name = if name == "substring" { "substr" } else { name };
        Ok(format!("{name}({})", values.join(", ")))
    }

    fn string_operand(&mut self, operand: &'q ParsedExpression) -> Written {
        let ty = self.known_type(operand)?;
        let sql = self.expression(operand)?;
        if is_string(&ty) {
            Ok(sql)
        } else {
            self.cast(sql, &ty, &LogicalType::VARCHAR)
        }
    }

    pub(super) fn coalesce(
        &mut self,
        call: &'q ParsedExpression,
        arguments: &[&'q ParsedExpression],
    ) -> Written {
        let ty = self.known_type(call)?;
        let mut values = Vec::new();
        for argument in arguments {
            values.push(self.converted(argument, &ty)?);
        }
        Ok(format!("COALESCE({})", values.join(", ")))
    }

    /// The result has the type of the first one, whatever they are compared as.
    pub(super) fn null_if(&mut self, left: &'q ParsedExpression, right: &'q ParsedExpression) -> Written {
        let ty = self.common_type(&[left, right])?;
        let value = self.expression(left)?;
        let compared = self.converted(left, &ty)?;
        let right = self.converted(right, &ty)?;
        Ok(if value == compared {
            format!("NULLIF({value}, {right})")
        } else {
            format!("(CASE WHEN {compared} = {right} THEN NULL ELSE {value} END)")
        })
    }
}
