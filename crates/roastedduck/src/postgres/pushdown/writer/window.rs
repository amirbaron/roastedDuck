//! Window functions.
use roastedduck_ast::{ParsedExpression, WindowBoundary as B, WindowExcludeMode, WindowExpression};
use roastedduck_function::cast::ValueCast;
use roastedduck_types::LogicalTypeId as L;

use super::types::{is_date_or_time, is_number};
use super::{Writer, Written, text, unsupported};
use crate::postgres::pushdown::capabilities::functions;
use crate::postgres::pushdown::constants::supports_value;

fn boundary(boundary: B, offset: &str) -> Written {
    Ok(match boundary {
        B::UnboundedPreceding => "UNBOUNDED PRECEDING".into(),
        B::UnboundedFollowing => "UNBOUNDED FOLLOWING".into(),
        B::CurrentRowRows | B::CurrentRowRange | B::CurrentRowGroups => "CURRENT ROW".into(),
        B::ExprPrecedingRows | B::ExprPrecedingRange | B::ExprPrecedingGroups => {
            format!("{offset} PRECEDING")
        }
        B::ExprFollowingRows | B::ExprFollowingRange | B::ExprFollowingGroups => {
            format!("{offset} FOLLOWING")
        }
        B::Invalid => return unsupported("a window without a boundary"),
    })
}

fn frame_mode(window: &WindowExpression) -> &'static str {
    let is = |boundaries: [B; 3]| boundaries.contains(&window.start) || boundaries.contains(&window.end);
    if is([B::CurrentRowRows, B::ExprPrecedingRows, B::ExprFollowingRows]) {
        "ROWS"
    } else if is([
        B::CurrentRowGroups,
        B::ExprPrecedingGroups,
        B::ExprFollowingGroups,
    ]) {
        "GROUPS"
    } else {
        "RANGE"
    }
}

impl<'q> Writer<'q> {
    pub(super) fn window(&mut self, call: &'q ParsedExpression, window: &'q WindowExpression) -> Written {
        let mut parts = Vec::new();
        if !window.partitions.is_empty() {
            parts.push(format!("PARTITION BY {}", self.list(&window.partitions)?));
        }
        if !window.orders.is_empty() {
            parts.push(format!("ORDER BY {}", self.order_list(&window.orders)?));
        }
        let is_default_frame = window.start == B::UnboundedPreceding
            && window.end == B::CurrentRowRange
            && window.exclude_clause == WindowExcludeMode::NoOther;
        if !is_default_frame {
            parts.push(self.frame(window)?);
        }
        let mut suffix = String::new();
        if let Some(filter) = &window.filter_expr {
            suffix = format!(" FILTER (WHERE {})", self.filter(filter)?);
        }
        suffix += &format!(" OVER ({})", parts.join(" "));
        let name = window.function_name().to_ascii_lowercase();
        let name = text(&name)?;
        let arguments: Vec<_> = window.children().collect();
        if functions::is_aggregate(name) {
            return self.aggregate_call(name, &arguments, false, "", &suffix);
        }
        let name = if name == "rank_dense" { "dense_rank" } else { name };
        let arguments = match (name, &*arguments) {
            // The value for rows that do not exist has the type of the others.
            ("lead" | "lag", [value, offset, default]) => {
                let ty = self.known_type(call)?;
                format!(
                    "{}, {}, {}",
                    self.converted(value, &ty)?,
                    self.integer_argument(name, offset)?,
                    self.converted(default, &ty)?
                )
            }
            ("lead" | "lag" | "nth_value", [value, number]) => {
                format!(
                    "{}, {}",
                    self.expression(value)?,
                    self.integer_argument(name, number)?
                )
            }
            ("ntile", [number]) => self.integer_argument(name, number)?,
            _ => self.list(arguments)?,
        };
        Ok(format!("{name}({arguments}){suffix}"))
    }

    fn frame(&mut self, window: &'q WindowExpression) -> Written {
        let mode = frame_mode(window);
        let mut offsets = [String::new(), String::new()];
        for (sql, offset) in offsets.iter_mut().zip([&window.start_expr, &window.end_expr]) {
            if let Some(offset) = offset {
                *sql = self.frame_offset(window, offset, mode)?;
            }
        }
        let exclude = match window.exclude_clause {
            WindowExcludeMode::NoOther => "",
            WindowExcludeMode::CurrentRow => " EXCLUDE CURRENT ROW",
            WindowExcludeMode::Group => " EXCLUDE GROUP",
            WindowExcludeMode::Ties => " EXCLUDE TIES",
        };
        Ok(format!(
            "{mode} BETWEEN {} AND {}{exclude}",
            boundary(window.start, &offsets[0])?,
            boundary(window.end, &offsets[1])?
        ))
    }

    /// How far a frame goes. For a range, the server wants a value that can be added to what
    /// the rows are ordered by.
    fn frame_offset(
        &mut self,
        window: &'q WindowExpression,
        offset: &'q ParsedExpression,
        mode: &str,
    ) -> Written {
        if mode != "RANGE" {
            return self.integer_argument("a frame", offset);
        }
        let [order] = &*window.orders else {
            return unsupported("RANGE frame with an offset requires a single ORDER BY key");
        };
        let key = self.known_type(&order.expression)?;
        let Some(value) = Self::literal_value(offset) else {
            return unsupported("non-constant RANGE frame offset");
        };
        let is_supported = if value.logical_type().id() == L::Interval {
            is_date_or_time(&key) || key.id() == L::Interval
        } else {
            is_number(&key)
        };
        if !is_supported {
            return unsupported("unsupported RANGE frame offset");
        }
        if value.logical_type().id() == L::Interval {
            return self.constant(&value);
        }
        match value.try_cast_as(&self.context.casts, &key, false) {
            Ok(value) if supports_value(&value) => self.constant(&value),
            _ => unsupported("unsupported RANGE frame offset"),
        }
    }
}
