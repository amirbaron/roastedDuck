//! SQL text of parse trees (DuckDB's `ToString` methods of parsed expressions, query
//! nodes, table refs and result modifiers).
//!
//! The binder names result columns after the text of their expressions, so this output
//! must match DuckDB's character for character.

use roastedduck_common::{ByteString, byte_format as format, byte_write as write};
use std::fmt;

use roastedduck_types::{LogicalType, LogicalTypeId, TypeInfo, TypeParameterValue, UnboundTypeInfo, Value};

use crate::keyword::{KeywordCategory, sql_identifier_bytes, write_optionally_quoted_with_bytes};
use crate::{
    AggregateHandling, BaseTableRef, CaseExpression, CommonTableExpressionMap, CteMaterialize,
    ExpressionClass, ExpressionListRef, ExpressionType, FunctionArgument, FunctionExpression, JoinRef,
    JoinRefType, LambdaExpression, LambdaSyntaxType, OperatorExpression, OrderByNode, OrderByNullType,
    OrderType, OrdinalityType, ParsedExpression, ParsedExpressionKind, PivotColumn, PivotRef,
    QualifiedColumnName, QualifiedNameToStringMode, QueryNode, QueryNodeKind, RecursiveCteNode,
    ResultModifier, SampleOptions, SelectNode, SelectStatement, SetOperationNode, SetOperationType, ShowRef,
    ShowType, StarExpression, SubqueryType, TableRef, TableRefKind, TypeExpression, WindowBoundary,
    WindowExcludeMode, WindowExpression,
};

/// The infix operator of a comparison or conjunction (DuckDB's `ExpressionTypeToOperator`),
/// or `""` for other expression types.
pub const fn expression_type_to_operator(ty: ExpressionType) -> &'static str {
    match ty {
        ExpressionType::CompareEqual => "=",
        ExpressionType::CompareNotequal => "!=",
        ExpressionType::CompareLessthan => "<",
        ExpressionType::CompareGreaterthan => ">",
        ExpressionType::CompareLessthanorequalto => "<=",
        ExpressionType::CompareGreaterthanorequalto => ">=",
        ExpressionType::CompareDistinctFrom => "IS DISTINCT FROM",
        ExpressionType::CompareNotDistinctFrom => "IS NOT DISTINCT FROM",
        ExpressionType::ConjunctionAnd => "AND",
        ExpressionType::ConjunctionOr => "OR",
        _ => "",
    }
}

/// DuckDB's `ExpressionTypeToString` (which differs from the enum's own names).
pub const fn expression_type_to_string(ty: ExpressionType) -> &'static str {
    use ExpressionType as E;
    match ty {
        E::OperatorCast | E::Cast => "CAST",
        E::OperatorNot => "NOT",
        E::OperatorIsNull => "IS_NULL",
        E::OperatorIsNotNull => "IS_NOT_NULL",
        E::OperatorUnpack => "UNPACK",
        E::CompareEqual => "EQUAL",
        E::CompareNotequal => "NOTEQUAL",
        E::CompareLessthan => "LESSTHAN",
        E::CompareGreaterthan => "GREATERTHAN",
        E::CompareLessthanorequalto => "LESSTHANOREQUALTO",
        E::CompareGreaterthanorequalto => "GREATERTHANOREQUALTO",
        E::CompareIn => "IN",
        E::CompareDistinctFrom => "DISTINCT_FROM",
        E::CompareNotDistinctFrom => "NOT_DISTINCT_FROM",
        E::ConjunctionAnd => "AND",
        E::ConjunctionOr => "OR",
        E::ValueConstant => "CONSTANT",
        E::ValueParameter => "PARAMETER",
        E::ValueTuple => "TUPLE",
        E::ValueTupleAddress => "TUPLE_ADDRESS",
        E::ValueNull => "NULL",
        E::ValueVector => "VECTOR",
        E::ValueScalar => "SCALAR",
        E::Aggregate => "AGGREGATE",
        E::WindowAggregate => "WINDOW_AGGREGATE",
        E::WindowRank => "RANK",
        E::WindowRankDense => "RANK_DENSE",
        E::WindowPercentRank => "PERCENT_RANK",
        E::WindowRowNumber => "ROW_NUMBER",
        E::WindowFirstValue => "FIRST_VALUE",
        E::WindowLastValue => "LAST_VALUE",
        E::WindowNthValue => "NTH_VALUE",
        E::WindowCumeDist => "CUME_DIST",
        E::WindowLead => "LEAD",
        E::WindowLag => "LAG",
        E::WindowNtile => "NTILE",
        E::WindowFill => "FILL",
        E::Function => "FUNCTION",
        E::CaseExpr => "CASE",
        E::OperatorNullif => "NULLIF",
        E::OperatorCoalesce => "COALESCE",
        E::OperatorTry => "TRY",
        E::ArrayExtract => "ARRAY_EXTRACT",
        E::ArraySlice => "ARRAY_SLICE",
        E::StructExtract => "STRUCT_EXTRACT",
        E::Subquery => "SUBQUERY",
        E::Star => "STAR",
        E::Placeholder => "PLACEHOLDER",
        E::ColumnRef => "COLUMN_REF",
        E::LambdaRef => "LAMBDA_REF",
        E::FunctionRef => "FUNCTION_REF",
        E::TableRef => "TABLE_REF",
        E::CompareNotIn => "COMPARE_NOT_IN",
        E::CompareBetween => "COMPARE_BETWEEN",
        E::CompareNotBetween => "COMPARE_NOT_BETWEEN",
        E::ValueDefault => "VALUE_DEFAULT",
        E::BoundRef => "BOUND_REF",
        E::BoundColumnRef => "BOUND_COLUMN_REF",
        E::BoundFunction => "BOUND_FUNCTION",
        E::BoundAggregate => "BOUND_AGGREGATE",
        E::GroupingFunction => "GROUPING",
        E::ArrayConstructor => "ARRAY_CONSTRUCTOR",
        E::TableStar => "TABLE_STAR",
        E::BoundUnnest => "BOUND_UNNEST",
        E::Collate => "COLLATE",
        E::PositionalReference => "POSITIONAL_REFERENCE",
        E::BoundLambdaRef => "BOUND_LAMBDA_REF",
        E::Lambda => "LAMBDA",
        E::Arrow => "ARROW",
        E::Type => "TYPE",
        E::BoundExpanded => "BOUND_EXPANDED",
        E::WindowFunction => "WINDOW_FUNCTION",
        E::Invalid => "INVALID",
    }
}

/// A value as SQL text (DuckDB's `Value::ToSQLString`).
pub fn value_to_sql_string(value: &Value) -> ByteString {
    value.to_sql_string()
}

/// `EnumUtil::ToString(JoinType)`.
fn join_type_name(join: crate::JoinType) -> &'static str {
    join.name()
}

fn join_list<T, R: AsRef<[u8]>>(
    items: &[T],
    separator: impl AsRef<[u8]>,
    render: impl Fn(&T) -> R,
) -> ByteString {
    let mut out = ByteString::new();
    for (index, item) in items.iter().enumerate() {
        if index > 0 {
            out.push_bytes(separator.as_ref());
        }
        out.push_bytes(render(item));
    }
    out
}

fn write_optionally_quoted(text: impl AsRef<[u8]>) -> ByteString {
    crate::keyword::write_optionally_quoted_bytes(text.as_ref())
}
fn sql_identifier(text: impl AsRef<[u8]>) -> ByteString {
    crate::keyword::sql_identifier_bytes(text.as_ref())
}
trait SqlWriter {
    fn write_bytes(&mut self, bytes: impl AsRef<[u8]>) -> fmt::Result;
}
impl SqlWriter for ByteString {
    fn write_bytes(&mut self, bytes: impl AsRef<[u8]>) -> fmt::Result {
        self.push_bytes(bytes);
        Ok(())
    }
}

impl ParsedExpression {
    /// The alias, or else the expression's text (DuckDB's `GetName`).
    pub fn name(&self) -> ByteString {
        if !self.alias.is_empty() {
            return self.alias.clone();
        }
        match &self.kind {
            ParsedExpressionKind::ColumnRef(column) => {
                column.column_names.last().cloned().unwrap_or_default()
            }
            ParsedExpressionKind::LambdaRef(lambda) => lambda.column_name.clone(),
            _ => self.to_sql_bytes(),
        }
    }
}

impl ParsedExpression {
    /// DuckDB's `ParsedExpression::ToString`. Rendering recurses as deep as the tree,
    /// which is only known while it runs (a stored view's or macro's): it grows the stack
    /// where it runs low ([`roastedduck_common::stack::grow`]).
    fn write_sql_bytes(&self, f: &mut ByteString) -> fmt::Result {
        roastedduck_common::stack::grow(|| self.write_sql_bytes_here(f))
    }

    fn write_sql_bytes_here(&self, f: &mut ByteString) -> fmt::Result {
        let ty = self.expression_type;
        match &self.kind {
            ParsedExpressionKind::Between(between) => write!(
                f,
                "({} BETWEEN {} AND {})",
                between.input, between.lower, between.upper
            ),
            ParsedExpressionKind::Case(case) => write_case(f, case),
            ParsedExpressionKind::Cast(cast) => {
                f.write_bytes(if cast.try_cast { "TRY_CAST(" } else { "CAST(" })?;
                write!(f, "{} AS ", cast.child)?;
                f.write_bytes(type_expression_to_string(cast.target_type()))?;
                f.write_bytes(")")
            }
            ParsedExpressionKind::Collate(collate) => {
                write!(
                    f,
                    "{} COLLATE {}",
                    collate.child,
                    sql_identifier(&collate.collation)
                )
            }
            ParsedExpressionKind::ColumnRef(column) => {
                f.write_bytes(join_list(&column.column_names, ".", |name| {
                    write_optionally_quoted(name)
                }))
            }
            ParsedExpressionKind::LambdaRef(lambda) => f.write_bytes(&lambda.column_name),
            ParsedExpressionKind::Comparison(comparison) => write!(
                f,
                "({} {} {})",
                comparison.left,
                expression_type_to_operator(ty),
                comparison.right
            ),
            ParsedExpressionKind::Conjunction(conjunction) => {
                let operator = format!(" {} ", expression_type_to_operator(ty));
                write!(
                    f,
                    "({})",
                    join_list(&conjunction.children, &operator, |value| format!("{value}"))
                )
            }
            ParsedExpressionKind::Constant(constant) => f.write_bytes(constant.literal.to_sql()),
            ParsedExpressionKind::Default => f.write_bytes("DEFAULT"),
            ParsedExpressionKind::Function(function) => f.write_bytes(function_to_string(function)),
            ParsedExpressionKind::Lambda(lambda) => write_lambda(f, lambda),
            ParsedExpressionKind::Operator(operator) => f.write_bytes(operator_to_string(ty, operator)),
            ParsedExpressionKind::Parameter(parameter) => write!(f, "${}", parameter.identifier),
            ParsedExpressionKind::PositionalReference(reference) => write!(f, "#{}", reference.index),
            ParsedExpressionKind::Star(star) => star.write_sql_bytes(f),
            ParsedExpressionKind::Subquery(subquery) => match subquery.subquery_type {
                SubqueryType::Any => write!(
                    f,
                    "({} {} ANY({}))",
                    subquery
                        .child
                        .as_deref()
                        .map(|value| format!("{value}"))
                        .unwrap_or_default(),
                    expression_type_to_operator(subquery.comparison_type),
                    subquery.subquery
                ),
                SubqueryType::Exists => write!(f, "EXISTS({})", subquery.subquery),
                SubqueryType::NotExists => write!(f, "NOT EXISTS({})", subquery.subquery),
                SubqueryType::Scalar | SubqueryType::Invalid => write!(f, "({})", subquery.subquery),
            },
            ParsedExpressionKind::Window(window) => f.write_bytes(window_to_string(window)),
            ParsedExpressionKind::Type(type_expression) => {
                f.write_bytes(type_expression_to_string(type_expression))
            }
            ParsedExpressionKind::Bound(bound) => f.write_bytes(&bound.text),
        }
    }
}

fn write_case(f: &mut ByteString, case: &CaseExpression) -> fmt::Result {
    f.write_bytes("CASE ")?;
    for check in &case.case_checks {
        write!(f, " WHEN ({}) THEN ({})", check.when_expr, check.then_expr)?;
    }
    write!(f, " ELSE {} END", case.else_expr)
}

/// The column references making up a lambda's parameter list, if it is well-formed
/// (DuckDB's `LambdaExpression::ExtractColumnRefExpressions`).
pub fn lambda_parameters(lambda: &LambdaExpression) -> Option<Vec<&ParsedExpression>> {
    match &lambda.lhs.kind {
        ParsedExpressionKind::ColumnRef(_) => Some(vec![&*lambda.lhs]),
        ParsedExpressionKind::Function(function) if function.function_name().as_bytes() == b"row" => {
            let parameters: Vec<&ParsedExpression> = function.children().collect();
            let all_columns = parameters
                .iter()
                .all(|child| child.expression_class() == ExpressionClass::ColumnRef);
            (all_columns && !parameters.is_empty()).then_some(parameters)
        }
        _ => None,
    }
}

fn write_lambda(f: &mut ByteString, lambda: &LambdaExpression) -> fmt::Result {
    if lambda.syntax_type != LambdaSyntaxType::LambdaKeyword {
        return write!(f, "({} -> {})", lambda.lhs, lambda.expr);
    }
    let parameters = lambda_parameters(lambda).unwrap_or_default();
    write!(
        f,
        "(lambda {}: {})",
        join_list(&parameters, ", ", |value| format!("{value}")),
        lambda.expr
    )
}

fn remove_postfix_marker(mut name: &[u8]) -> ByteString {
    let marker = b"__postfix";
    let mut output = ByteString::new();
    while let Some(offset) = name.windows(marker.len()).position(|part| part == marker) {
        output.push_bytes(&name[..offset]);
        name = &name[offset + marker.len()..];
    }
    output.push_bytes(name);
    output
}

/// DuckDB's `FunctionExpression::ToString`.
fn function_to_string(function: &FunctionExpression) -> ByteString {
    let name = function.function_name();
    let arguments = &function.arguments;
    if function.is_operator {
        match arguments.as_slice() {
            [child] => {
                let child = &child.expression;
                return if name.windows(b"__postfix".len()).any(|part| part == b"__postfix") {
                    format!("(({child}){})", remove_postfix_marker(name))
                } else {
                    format!("({name}({child}))")
                };
            }
            [left, right] => return format!("({} {name} {})", left.expression, right.expression),
            _ => {}
        }
    }
    // the full qualification: the schema path can be nested (s1.s2.s3.my_macro)
    let mut result = function
        .qualified_name
        .qualification_to_sql(QualifiedNameToStringMode::Default);
    result.push_bytes(sql_identifier_bytes(name));
    result.push(b'(');
    if function.distinct {
        result.push_bytes("DISTINCT ");
    }
    result.push_bytes(join_list(arguments, ", ", function_argument_to_string));
    // ordered aggregate - WITHIN GROUP is only accepted for mode, other aggregates take
    // the ORDER BY as an argument
    let orders = &function.order_bys.orders;
    if !orders.is_empty() {
        if arguments.is_empty() && name.eq_ignore_ascii_case(b"mode") {
            result.push_bytes(") WITHIN GROUP (");
        }
        result.push_bytes(" ORDER BY ");
        result.push_bytes(join_list(orders, ", ", |value| format!("{value}")));
    }
    result.push(b')');
    if let Some(filter) = &function.filter {
        let _ = write!(result, " FILTER (WHERE {filter})");
    }
    if function.export_state {
        result.push_bytes(" EXPORT_STATE");
    }
    result
}

/// `FunctionArgument::ToString`: `name := expression` for a named argument.
fn function_argument_to_string(argument: &FunctionArgument) -> ByteString {
    if argument.name.is_empty() {
        argument.expression.to_sql_bytes()
    } else {
        format!(
            "{} := {}",
            sql_identifier_bytes(&argument.name),
            argument.expression
        )
    }
}

/// DuckDB's `OperatorExpression::ToString`.
fn operator_to_string(ty: ExpressionType, operator: &OperatorExpression) -> ByteString {
    let children = &operator.children;
    let child = |i: usize| {
        children
            .get(i)
            .map(|value| format!("{value}"))
            .unwrap_or_default()
    };
    let infix = expression_type_to_operator(ty);
    if !infix.is_empty() {
        return format!("{} {infix} {}", child(0), child(1));
    }
    let all = || join_list(children, ", ", |value| format!("{value}"));
    match ty {
        ExpressionType::CompareIn | ExpressionType::CompareNotIn => {
            let keyword = if ty == ExpressionType::CompareIn {
                " IN "
            } else {
                " NOT IN "
            };
            let list = join_list(children.get(1..).unwrap_or_default(), ", ", |value| {
                format!("{value}")
            });
            format!("({}{keyword}({list}))", child(0))
        }
        ExpressionType::OperatorUnpack => format!("UNPACK({})", child(0)),
        ExpressionType::OperatorTry => format!("TRY({})", child(0)),
        ExpressionType::OperatorNot => format!("({} {})", expression_type_to_string(ty), all()),
        ExpressionType::GroupingFunction | ExpressionType::OperatorCoalesce => {
            format!("{}({})", expression_type_to_string(ty), all())
        }
        ExpressionType::OperatorIsNull => format!("({} IS NULL)", child(0)),
        ExpressionType::OperatorIsNotNull => format!("({} IS NOT NULL)", child(0)),
        ExpressionType::ArrayExtract => format!("{}[{}]", child(0), child(1)),
        ExpressionType::ArraySlice => {
            let is_empty_bound = |bound: &ByteString| bound == "[]" || bound == "list_value()";
            let mut begin = child(1);
            if is_empty_bound(&begin) {
                begin.clear();
            }
            let mut end = child(2);
            if is_empty_bound(&end) {
                end = if children.len() == 4 {
                    ByteString::from("-")
                } else {
                    ByteString::new()
                };
            }
            if children.len() == 4 {
                format!("{}[{begin}:{end}:{}]", child(0), child(3))
            } else {
                format!("{}[{begin}:{end}]", child(0))
            }
        }
        ExpressionType::StructExtract => {
            let is_constant = children
                .get(1)
                .is_some_and(|field| field.expression_type == ExpressionType::ValueConstant);
            if !is_constant {
                return ByteString::new();
            }
            let field = child(1);
            let inner = field.get(1..field.len().saturating_sub(1)).unwrap_or_default();
            format!("({}).{}", child(0), sql_identifier(inner))
        }
        ExpressionType::ArrayConstructor => format!("(ARRAY[{}])", all()),
        _ => ByteString::new(),
    }
}

fn units(boundary: WindowBoundary, rows: WindowBoundary, range: WindowBoundary) -> &'static str {
    if boundary == rows {
        "ROWS"
    } else if boundary == range {
        "RANGE"
    } else {
        "GROUPS"
    }
}

/// DuckDB's `WindowExpression::ToString`.
fn window_to_string(window: &WindowExpression) -> ByteString {
    use WindowBoundary as B;
    // the qualification (if any) already ends in a "."
    let mut result = window
        .qualified_name
        .qualification_to_sql(QualifiedNameToStringMode::Default);
    result.push_bytes(window.function_name());
    result.push(b'(');
    let mut first = true;
    for argument in &window.arguments {
        if !first {
            result.push_bytes(", ");
        }
        if window.distinct && first {
            result.push_bytes("DISTINCT ");
        }
        result.push_bytes(function_argument_to_string(argument));
        first = false;
    }
    if !window.arg_orders.is_empty() {
        result.push_bytes(" ORDER BY ");
        result.push_bytes(join_list(&window.arg_orders, ", ", |value| format!("{value}")));
    }
    if window.ignore_nulls {
        result.push_bytes(" IGNORE NULLS");
    }
    if let Some(filter) = &window.filter_expr {
        let _ = write!(result, ") FILTER (WHERE {filter}");
    }
    result.push_bytes(") OVER (");
    let mut separator = "";
    if !window.partitions.is_empty() {
        result.push_bytes("PARTITION BY ");
        result.push_bytes(join_list(&window.partitions, ", ", |value| format!("{value}")));
        separator = " ";
    }
    if !window.orders.is_empty() {
        result.push_bytes(separator);
        result.push_bytes("ORDER BY ");
        result.push_bytes(join_list(&window.orders, ", ", |value| format!("{value}")));
        separator = " ";
    }
    let expr_text = |expr: &Option<Box<ParsedExpression>>| {
        expr.as_deref()
            .map(|value| format!("{value}"))
            .unwrap_or_default()
    };
    let mut unit = "ROWS";
    let mut from: ByteString = ByteString::from("");
    match window.start {
        B::CurrentRowRange | B::CurrentRowRows | B::CurrentRowGroups => {
            from = ByteString::from("CURRENT ROW");
            unit = units(window.start, B::CurrentRowRows, B::CurrentRowRange);
        }
        B::UnboundedPreceding => {
            if window.end != B::CurrentRowRange {
                from = ByteString::from("UNBOUNDED PRECEDING");
            }
        }
        B::ExprPrecedingRows | B::ExprPrecedingRange | B::ExprPrecedingGroups => {
            from = format!("{} PRECEDING", expr_text(&window.start_expr));
            unit = units(window.start, B::ExprPrecedingRows, B::ExprPrecedingRange);
        }
        B::ExprFollowingRows | B::ExprFollowingRange | B::ExprFollowingGroups => {
            from = format!("{} FOLLOWING", expr_text(&window.start_expr));
            unit = units(window.start, B::ExprFollowingRows, B::ExprFollowingRange);
        }
        B::UnboundedFollowing | B::Invalid => {}
    }
    let mut to: ByteString = ByteString::from("");
    match window.end {
        B::CurrentRowRange => {
            if window.start != B::UnboundedPreceding {
                to = ByteString::from("CURRENT ROW");
                unit = "RANGE";
            }
        }
        B::CurrentRowRows | B::CurrentRowGroups => {
            to = ByteString::from("CURRENT ROW");
            unit = units(window.end, B::CurrentRowRows, B::CurrentRowRange);
        }
        B::UnboundedPreceding => to = ByteString::from("UNBOUNDED PRECEDING"),
        B::UnboundedFollowing => to = ByteString::from("UNBOUNDED FOLLOWING"),
        B::ExprPrecedingRows | B::ExprPrecedingRange | B::ExprPrecedingGroups => {
            to = format!("{} PRECEDING", expr_text(&window.end_expr));
            unit = units(window.end, B::ExprPrecedingRows, B::ExprPrecedingRange);
        }
        B::ExprFollowingRows | B::ExprFollowingRange | B::ExprFollowingGroups => {
            to = format!("{} FOLLOWING", expr_text(&window.end_expr));
            unit = units(window.end, B::ExprFollowingRows, B::ExprFollowingRange);
        }
        B::Invalid => {}
    }
    if window.exclude_clause != WindowExcludeMode::NoOther {
        if from.is_empty() {
            from = ByteString::from("UNBOUNDED PRECEDING");
        }
        if to.is_empty() {
            to = ByteString::from("CURRENT ROW");
            unit = "RANGE";
        }
    }
    if !from.is_empty() || !to.is_empty() {
        result.push_bytes(separator);
        result.push_bytes(unit);
    }
    match (from.is_empty(), to.is_empty()) {
        (false, false) => {
            let _ = write!(result, " BETWEEN {from} AND {to}");
        }
        (false, true) => {
            let _ = write!(result, " {from}");
        }
        (true, false) => {
            let _ = write!(result, " {to}");
        }
        (true, true) => {}
    }
    match window.exclude_clause {
        WindowExcludeMode::NoOther => {}
        WindowExcludeMode::CurrentRow => result.push_bytes(" EXCLUDE CURRENT ROW"),
        WindowExcludeMode::Group => result.push_bytes(" EXCLUDE GROUP"),
        WindowExcludeMode::Ties => result.push_bytes(" EXCLUDE TIES"),
    }
    result.push(b')');
    result
}

/// DuckDB's `LogicalType::ToString` for types in parse trees: unbound types print as
/// the type expression they were parsed from.
pub fn logical_type_to_string(ty: &LogicalType) -> ByteString {
    match ty.info() {
        Some(TypeInfo::Unbound(info)) if ty.id() == LogicalTypeId::Unbound => unbound_type_to_string(info),
        _ => ty.to_bytes(),
    }
}

/// [`type_expression_to_string`] for the unbound type form of a type expression.
fn unbound_type_to_string(info: &UnboundTypeInfo) -> ByteString {
    let mut result = ByteString::new();
    if !info.catalog.is_empty() {
        let _ = write!(result, "{}.", write_optionally_quoted(&info.catalog));
    }
    for component in info.schema.path() {
        let _ = write!(result, "{}.", write_optionally_quoted(&component));
    }
    let param = |value: &TypeParameterValue| match value {
        TypeParameterValue::Type(ty) => unbound_type_to_string(ty),
        TypeParameterValue::Constant(value) => value_to_sql_string(value),
    };
    let params = &info.parameters;
    let named = |kind: &str| {
        let fields: Vec<ByteString> = params
            .iter()
            .map(|p| format!("{} {}", write_optionally_quoted(&p.name), param(&p.value)))
            .collect();
        format!("{kind}({})", ByteString::join(&fields, ", "))
    };
    if result.is_empty() {
        match (info.name.to_ascii_uppercase().as_slice(), params.as_slice()) {
            (b"LIST", [child]) => return format!("{}[]", param(&child.value)),
            (b"ARRAY", [child, size]) => return format!("{}[{}]", param(&child.value), param(&size.value)),
            (b"STRUCT", []) => return "STRUCT".into(),
            (b"STRUCT", _) => return named("STRUCT"),
            (b"UNION", []) => return "UNION".into(),
            (b"UNION", _) => return named("UNION"),
            (b"MAP", [key, value]) => return format!("MAP({}, {})", param(&key.value), param(&value.value)),
            (b"VARCHAR", [.., last]) if last.name.eq_ignore_ascii_case("collation") => {
                if let TypeParameterValue::Constant(value) = &last.value {
                    let collation = value.to_varchar().unwrap_or_default();
                    return format!("VARCHAR COLLATE {}", sql_identifier(&collation));
                }
            }
            (b"INTERVAL", [_, ..]) => return "INTERVAL".into(),
            _ => {}
        }
    }
    result.push_bytes(write_optionally_quoted_with_bytes(
        &info.name,
        b'"',
        true,
        KeywordCategory::ColName,
    ));
    if !params.is_empty() {
        let rendered: Vec<ByteString> = params.iter().map(|p| param(&p.value)).collect();
        let _ = write!(result, "({})", ByteString::join(&rendered, ", "));
    }
    result
}

/// DuckDB's `TypeExpression::ToString`.
pub(crate) fn type_expression_to_string(ty: &TypeExpression) -> ByteString {
    let qualification = ty
        .qualified_name
        .qualification_to_sql(QualifiedNameToStringMode::Default);
    let params = &ty.children;
    let name = ty.type_name().as_bytes();
    let child = |param: &ParsedExpression| -> ByteString {
        match &param.kind {
            ParsedExpressionKind::Type(inner) => type_expression_to_string(inner),
            _ => param.to_sql_bytes(),
        }
    };
    if qualification.is_empty() {
        let named = |kind: &str| {
            let fields = join_list(params, ", ", |param| {
                format!("{} {}", sql_identifier_bytes(&param.alias), child(param))
            });
            format!("{kind}({fields})")
        };
        // type names compare like identifiers: case-insensitively
        let upper = name.to_ascii_uppercase();
        match (upper.as_slice(), params.as_slice()) {
            (b"LIST", [element]) => return format!("{}[]", child(element)),
            (b"ARRAY", [element, size]) => return format!("{}[{}]", child(element), child(size)),
            (b"STRUCT", []) => return "STRUCT".into(),
            (b"STRUCT", _) => return named("STRUCT"),
            (b"UNION", []) => return "UNION".into(),
            (b"UNION", _) => return named("UNION"),
            (b"MAP", [key, value]) => return format!("MAP({}, {})", child(key), child(value)),
            (b"VARCHAR", [.., last]) if last.alias.as_bytes() == b"collation" => {
                if let ParsedExpressionKind::Constant(constant) = &last.kind {
                    let collation = constant
                        .literal
                        .to_value()
                        .and_then(|value| value.to_varchar())
                        .unwrap_or_default();
                    return format!("VARCHAR COLLATE {}", sql_identifier(&collation));
                }
            }
            // interval type parameters are ignored
            (b"INTERVAL", [_, ..]) => return "INTERVAL".into(),
            _ => {}
        }
    }
    let mut result = qualification;
    // TUPLE is a 2.0 type roastedDuck's 1.5 type ids do not have yet
    let builtin = name.eq_ignore_ascii_case(b"TUPLE")
        || roastedduck_types::builtin_type_id(name)
            .is_some_and(|id| !matches!(id, LogicalTypeId::Unbound | LogicalTypeId::SqlNull));
    if builtin {
        result.push_bytes(name);
    } else {
        result.push_bytes(sql_identifier_bytes(name));
    }
    if !params.is_empty() {
        let _ = write!(result, "({})", join_list(params, ", ", |param| child(param)));
    }
    result
}

impl StarExpression {
    /// DuckDB's `StarExpression::ToString`.
    fn write_sql_bytes(&self, f: &mut ByteString) -> fmt::Result {
        if let Some(expr) = &self.expr {
            return write!(f, "COLUMNS({expr})");
        }
        if self.columns {
            f.write_bytes("COLUMNS(")?;
        }
        if self.relation_name.is_empty() {
            f.write_bytes("*")?;
        } else {
            write!(f, "{}.*", sql_identifier_bytes(&self.relation_name))?;
        }
        if !self.exclude_list.is_empty() {
            write!(
                f,
                " EXCLUDE ({})",
                join_list(&self.exclude_list, ", ", |value| format!("{value}"))
            )?;
        }
        if !self.replace_list.is_empty() {
            let entries: Vec<ByteString> = self
                .replace_list
                .iter()
                .map(|(name, expr)| format!("{expr} AS {}", write_optionally_quoted(name)))
                .collect();
            write!(f, " REPLACE ({})", ByteString::join(&entries, ", "))?;
        }
        if !self.rename_list.is_empty() {
            let entries: Vec<ByteString> = self
                .rename_list
                .iter()
                .map(|(name, alias)| format!("{name} AS {}", write_optionally_quoted(alias)))
                .collect();
            write!(f, " RENAME ({})", ByteString::join(&entries, ", "))?;
        }
        if self.columns {
            f.write_bytes(")")?;
        }
        Ok(())
    }
}

impl QualifiedColumnName {
    /// DuckDB's `QualifiedColumnName::ToString`.
    fn write_sql_bytes(&self, f: &mut ByteString) -> fmt::Result {
        for part in [&self.catalog, &self.schema, &self.table] {
            if !part.is_empty() {
                write!(f, "{}.", write_optionally_quoted(part))?;
            }
        }
        f.write_bytes(write_optionally_quoted(&self.column))
    }
}

impl OrderByNode {
    /// DuckDB's `OrderByNode::ToString`.
    fn write_sql_bytes(&self, f: &mut ByteString) -> fmt::Result {
        write!(f, "{}", self.expression)?;
        match self.order_type {
            OrderType::Ascending => f.write_bytes(" ASC")?,
            OrderType::Descending => f.write_bytes(" DESC")?,
            OrderType::Invalid | OrderType::OrderDefault => {}
        }
        match self.null_order {
            OrderByNullType::NullsFirst => f.write_bytes(" NULLS FIRST"),
            OrderByNullType::NullsLast => f.write_bytes(" NULLS LAST"),
            OrderByNullType::Invalid | OrderByNullType::OrderDefault => Ok(()),
        }
    }
}

impl SelectStatement {
    fn write_sql_bytes(&self, f: &mut ByteString) -> fmt::Result {
        self.node.write_sql_bytes(f)
    }
}

impl CommonTableExpressionMap {
    /// The `WITH ...` clause, or `""` without CTEs (DuckDB's `CommonTableExpressionMap::ToString`).
    pub fn to_sql(&self) -> ByteString {
        if self.map.is_empty() {
            return ByteString::new();
        }
        let recursive = self
            .map
            .iter()
            .any(|(_, cte)| matches!(cte.query_node.kind, QueryNodeKind::RecursiveCte(_)));
        let mut result = ByteString::from("WITH ");
        if recursive {
            result.push_bytes("RECURSIVE ");
        }
        let mut first = true;
        for (name, cte) in self.map.iter() {
            if !first {
                result.push_bytes(", ");
            }
            first = false;
            result.push_bytes(write_optionally_quoted(name));
            if !cte.aliases.is_empty() {
                let _ = write!(
                    result,
                    " ({})",
                    join_list(&cte.aliases, ", ", |a| write_optionally_quoted(a))
                );
            }
            if !cte.key_targets.is_empty() {
                let _ = write!(
                    result,
                    " USING KEY ({}) ",
                    join_list(&cte.key_targets, ", ", |value| {
                        if value.alias.is_empty() {
                            value.to_sql_bytes()
                        } else {
                            format!("{value} AS {}", sql_identifier_bytes(&value.alias))
                        }
                    })
                );
            }
            result.push_bytes(match cte.materialized {
                CteMaterialize::CteMaterializeAlways => " AS MATERIALIZED (",
                CteMaterialize::CteMaterializeNever => " AS NOT MATERIALIZED (",
                CteMaterialize::CteMaterializeDefault => " AS (",
            });
            let _ = write!(result, "{})", cte.query_node);
        }
        result.push(b' ');
        result
    }
}

impl QueryNode {
    /// `ORDER BY` / `LIMIT` / `OFFSET` of this node (DuckDB's `ResultModifiersToString`).
    fn modifiers_to_sql(&self) -> ByteString {
        let mut result = ByteString::new();
        for modifier in &self.modifiers {
            match modifier {
                ResultModifier::Order(order) => {
                    let _ = write!(
                        result,
                        " ORDER BY {}",
                        join_list(&order.orders, ", ", |value| format!("{value}"))
                    );
                }
                ResultModifier::Limit(limit) => {
                    if let Some(value) = &limit.limit {
                        if limit.limit_type == crate::LimitValueType::Percentage {
                            let _ = write!(result, " LIMIT ({value}) %");
                        } else {
                            let _ = write!(result, " LIMIT {value}");
                        }
                    }
                    if let Some(offset) = &limit.offset {
                        let _ = write!(result, " OFFSET {offset}");
                    }
                }
                ResultModifier::Distinct(_) => {}
            }
        }
        result
    }
}

impl QueryNode {
    /// DuckDB's `QueryNode::ToString`, growing the stack as expressions do.
    fn write_sql_bytes(&self, f: &mut ByteString) -> fmt::Result {
        roastedduck_common::stack::grow(|| self.write_sql_bytes_here(f))
    }

    fn write_sql_bytes_here(&self, f: &mut ByteString) -> fmt::Result {
        match &self.kind {
            QueryNodeKind::Select(select) => f.write_bytes(select_to_sql(self, select)),
            QueryNodeKind::SetOperation(setop) => f.write_bytes(setop_to_sql(self, setop)),
            QueryNodeKind::RecursiveCte(cte) => f.write_bytes(recursive_cte_to_sql(self, cte)),
            QueryNodeKind::Insert(insert) => {
                let statement = crate::InsertStatement {
                    select_statement: insert.select_statement.clone(),
                    columns: insert.columns.clone(),
                    catalog: insert.qualified_name.catalog().clone(),
                    schema: insert.qualified_name.schema_key(),
                    table: insert.qualified_name.name().clone(),
                    table_ref: insert.table_ref.clone(),
                    returning_list: insert.returning_list.clone(),
                    on_conflict_info: insert.on_conflict_info.clone(),
                    cte_map: self.cte_map.clone(),
                    default_values: insert.default_values,
                    column_order: insert.column_order,
                };
                statement.write_sql_bytes(f)
            }
            QueryNodeKind::Update(update) => f.write_bytes(update_to_sql(self, update)),
            QueryNodeKind::Delete(delete) => f.write_bytes(delete_to_sql(self, delete)),
            QueryNodeKind::Merge(merge) => f.write_bytes(merge_to_sql(self, merge)),
            // TODO(M3): `CopyInfo::ToString` (data-modifying CTEs with COPY).
            QueryNodeKind::Copy(_) => f.write_bytes("COPY"),
        }
    }
}

fn sample_to_sql(sample: &SampleOptions) -> ByteString {
    let mut result = format!(
        " USING SAMPLE {}",
        sample.sample_size.to_varchar().unwrap_or_default()
    );
    if sample.is_percentage {
        result.push(b'%');
    }
    let _ = write!(result, " ({}", sample.method.name());
    if let Some(seed) = sample.seed {
        let _ = write!(result, ", {seed}");
    }
    result.push(b')');
    result
}

/// DuckDB's `SelectNode::ToString`.
fn select_to_sql(node: &QueryNode, select: &SelectNode) -> ByteString {
    if let TableRefKind::Show(_) = &select.from_table.kind {
        return select.from_table.to_sql_bytes();
    }
    let mut result = node.cte_map.to_sql();
    result.push_bytes("SELECT ");
    for modifier in &node.modifiers {
        if let ResultModifier::Distinct(distinct) = modifier {
            result.push_bytes("DISTINCT ");
            if !distinct.distinct_on_targets.is_empty() {
                let _ = write!(
                    result,
                    "ON ({}) ",
                    join_list(&distinct.distinct_on_targets, ", ", |value| format!("{value}"))
                );
            }
        }
    }
    result.push_bytes(join_list(&select.select_list, ", ", |expr| {
        if expr.alias.is_empty() {
            expr.to_sql_bytes()
        } else {
            format!("{expr} AS {}", sql_identifier(&expr.alias))
        }
    }));
    if !matches!(select.from_table.kind, TableRefKind::Empty) {
        let _ = write!(result, " FROM {}", select.from_table);
    }
    if let Some(condition) = &select.where_clause {
        let _ = write!(result, " WHERE {condition}");
    }
    if !select.group_sets.is_empty() {
        result.push_bytes(" GROUP BY ");
        let multiple = select.group_sets.len() > 1;
        if multiple {
            result.push_bytes("GROUPING SETS (");
        }
        for (i, set) in select.group_sets.iter().enumerate() {
            if i > 0 {
                result.push(b',');
            }
            if set.is_empty() {
                result.push_bytes("()");
                continue;
            }
            if multiple {
                result.push(b'(');
            }
            let groups: Vec<ByteString> = set
                .iter()
                .filter_map(|&index| usize::try_from(index).ok())
                .filter_map(|index| select.group_expressions.get(index))
                .map(|value| format!("{value}"))
                .collect();
            result.push_bytes(ByteString::join(&groups, ", "));
            if multiple {
                result.push(b')');
            }
        }
        if multiple {
            result.push(b')');
        }
    } else if select.aggregate_handling == AggregateHandling::ForceAggregates {
        result.push_bytes(" GROUP BY ALL");
    }
    if let Some(having) = &select.having {
        let _ = write!(result, " HAVING {having}");
    }
    if let Some(qualify) = &select.qualify {
        let _ = write!(result, " QUALIFY {qualify}");
    }
    if let Some(sample) = &select.sample {
        result.push_bytes(sample_to_sql(sample));
    }
    format!("{}{}", result, node.modifiers_to_sql())
}

/// DuckDB's `SetOperationNode::ToString`.
fn setop_to_sql(node: &QueryNode, setop: &SetOperationNode) -> ByteString {
    let mut result = node.cte_map.to_sql();
    let Some((first, rest)) = setop.children.split_first() else {
        return result;
    };
    let _ = write!(result, "({first}) ");
    let keyword = match (setop.setop_type, setop.setop_all) {
        (SetOperationType::Union, true) => "UNION ALL",
        (SetOperationType::Union, false) => "UNION",
        (SetOperationType::UnionByName, true) => "UNION ALL BY NAME",
        (SetOperationType::UnionByName, false) => "UNION BY NAME",
        (SetOperationType::Except, true) => "EXCEPT ALL",
        (SetOperationType::Except, false) => "EXCEPT",
        (SetOperationType::Intersect, true) => "INTERSECT ALL",
        (SetOperationType::Intersect, false) => "INTERSECT",
        (SetOperationType::None, _) => "",
    };
    for child in rest {
        let _ = write!(result, "{keyword} ({child})");
    }
    format!("{}{}", result, node.modifiers_to_sql())
}

/// DuckDB's `RecursiveCTENode::ToString`.
fn recursive_cte_to_sql(node: &QueryNode, cte: &RecursiveCteNode) -> ByteString {
    let mut result = node.cte_map.to_sql();
    let _ = write!(result, "({}) UNION ", cte.left);
    if cte.union_all {
        result.push_bytes("ALL ");
    }
    let _ = write!(result, "({})", cte.right);
    result
}

impl TableRef {
    /// ` AS alias(col, ...)` (DuckDB's `TableRef::AliasToString`).
    fn alias_to_sql(&self, column_name_alias: &[ByteString]) -> ByteString {
        let mut result = ByteString::new();
        if !self.alias.is_empty() {
            let _ = write!(result, " AS {}", sql_identifier(&self.alias));
        }
        if !column_name_alias.is_empty() {
            let _ = write!(
                result,
                "({})",
                join_list(column_name_alias, ", ", |name| write_optionally_quoted(name))
            );
        }
        result
    }

    /// ` TABLESAMPLE ...` (DuckDB's `TableRef::SampleToString`).
    fn sample_to_sql(&self) -> ByteString {
        let Some(sample) = &self.sample else {
            return ByteString::new();
        };
        let mut result = format!(
            " TABLESAMPLE {}({} {})",
            sample.method.name(),
            sample.sample_size.to_varchar().unwrap_or_default(),
            if sample.is_percentage { "PERCENT" } else { "ROWS" }
        );
        if let Some(seed) = sample.seed {
            let _ = write!(result, "REPEATABLE ({seed})");
        }
        result
    }

    fn base_to_sql(&self, mut text: ByteString, column_name_alias: &[ByteString]) -> ByteString {
        text.push_bytes(self.alias_to_sql(column_name_alias));
        text.push_bytes(self.sample_to_sql());
        text
    }
}

impl TableRef {
    /// DuckDB's `TableRef::ToString`, growing the stack as expressions do.
    fn write_sql_bytes(&self, f: &mut ByteString) -> fmt::Result {
        roastedduck_common::stack::grow(|| self.write_sql_bytes_here(f))
    }

    fn write_sql_bytes_here(&self, f: &mut ByteString) -> fmt::Result {
        let text = match &self.kind {
            TableRefKind::BaseTable(base) => base_table_to_sql(self, base),
            TableRefKind::Join(join) => join_to_sql(join),
            TableRefKind::Subquery(subquery) => {
                self.base_to_sql(format!("({})", subquery.subquery), &subquery.column_name_alias)
            }
            TableRefKind::TableFunction(function) => {
                let mut text = function.function.to_sql_bytes();
                if function.with_ordinality == OrdinalityType::WithOrdinality {
                    text.push_bytes(" WITH ORDINALITY");
                }
                self.base_to_sql(text, &function.column_name_alias)
            }
            TableRefKind::Empty => ByteString::new(),
            TableRefKind::ExpressionList(list) => self.base_to_sql(values_to_sql(list), &list.expected_names),
            TableRefKind::Pivot(pivot) => pivot_to_sql(self, pivot),
            TableRefKind::Show(show) => show_to_sql(show),
            TableRefKind::ColumnData(column_data) => {
                let text = column_data
                    .collection
                    .as_ref()
                    .map(|value| format!("{value}"))
                    .unwrap_or_default();
                self.base_to_sql(text, &column_data.expected_names)
            }
        };
        f.write_bytes(&text)
    }
}

fn base_table_to_sql(table_ref: &TableRef, base: &BaseTableRef) -> ByteString {
    let mut result = base.qualified_name.to_sql(QualifiedNameToStringMode::Default);
    result.push_bytes(table_ref.alias_to_sql(&base.column_name_alias));
    if let Some(at) = &base.at_clause {
        let _ = write!(result, " AT ({} => {})", at.unit, at.expr);
    }
    format!("{}{}", result, table_ref.sample_to_sql())
}

fn join_to_sql(join: &JoinRef) -> ByteString {
    let mut result = ByteString::new();
    if !join.is_implicit {
        result.push(b'(');
    }
    let _ = write!(result, "{} ", join.left);
    let join_type = join_type_name(join.join_type);
    let standard_syntax = matches!(
        join.join_type,
        crate::JoinType::Inner
            | crate::JoinType::Left
            | crate::JoinType::Right
            | crate::JoinType::Outer
            | crate::JoinType::Semi
            | crate::JoinType::Anti
    );
    match join.ref_type {
        JoinRefType::Regular if standard_syntax => {
            let _ = write!(result, "{join_type} JOIN ");
        }
        JoinRefType::Regular => {
            let _ = write!(result, "JOIN BY (TYPE {join_type}) ");
        }
        JoinRefType::Nearest => {
            let _ = write!(result, "{join_type} JOIN ");
        }
        JoinRefType::Natural => {
            let _ = write!(result, "NATURAL {join_type} JOIN ");
        }
        JoinRefType::Asof => {
            let _ = write!(result, "ASOF {join_type} JOIN ");
        }
        JoinRefType::Cross => result.push_bytes(if join.is_implicit { ", " } else { "CROSS JOIN " }),
        JoinRefType::Positional => result.push_bytes("POSITIONAL JOIN "),
        JoinRefType::Dependent => result.push_bytes("DEPENDENT JOIN "),
    }
    let _ = write!(result, "{}", join.right);
    if join.ref_type == JoinRefType::Nearest {
        result.push_bytes(if join.nearest_approx { " APPROX" } else { " EXACT" });
        let _ = write!(result, " NEAREST {}", join.nearest_count);
        result.push_bytes(if join.nearest_order_type == crate::OrderType::Descending {
            " BY SIMILARITY "
        } else {
            " BY DISTANCE "
        });
        if let Some(ranking) = &join.ranking_expression {
            let _ = write!(result, "{ranking}");
        }
    } else if let Some(condition) = &join.condition {
        let _ = write!(result, " ON ({condition})");
    } else if !join.using_columns.is_empty() {
        let _ = write!(
            result,
            " USING ({})",
            join_list(&join.using_columns, ", ", |name| sql_identifier_bytes(name))
        );
    }
    if !join.is_implicit {
        result.push(b')');
    }
    result
}

fn values_to_sql(list: &ExpressionListRef) -> ByteString {
    let rows = join_list(&list.values, ", ", |row| {
        format!("({})", join_list(row, ", ", |value| format!("{value}")))
    });
    format!("(VALUES {rows})")
}

fn pivot_column_to_sql(pivot: &PivotColumn) -> ByteString {
    let mut result = ByteString::new();
    if !pivot.unpivot_names.is_empty() {
        if let [name] = pivot.unpivot_names.as_slice() {
            result.push_bytes(write_optionally_quoted(name));
        } else {
            let _ = write!(
                result,
                "({})",
                join_list(&pivot.unpivot_names, ", ", |name| write_optionally_quoted(name))
            );
        }
    } else if !pivot.pivot_expressions.is_empty() {
        let _ = write!(
            result,
            "({})",
            join_list(&pivot.pivot_expressions, ", ", |value| format!("{value}"))
        );
    }
    result.push_bytes(" IN ");
    if pivot.pivot_enum.is_empty() {
        let entries = join_list(&pivot.entries, ", ", |entry| {
            let mut text = if let Some(expr) = &entry.star_expr {
                expr.to_sql_bytes()
            } else if let [value] = entry.values.as_slice() {
                value_to_sql_string(value)
            } else {
                format!("({})", join_list(&entry.values, ", ", value_to_sql_string))
            };
            if !entry.alias.is_empty() {
                let _ = write!(text, " AS {}", write_optionally_quoted(&entry.alias));
            }
            text
        });
        let _ = write!(result, "({entries})");
    } else {
        result.push_bytes(write_optionally_quoted(&pivot.pivot_enum));
    }
    result
}

fn pivot_to_sql(table_ref: &TableRef, pivot: &PivotRef) -> ByteString {
    let mut result = pivot.source.to_sql_bytes();
    if pivot.aggregates.is_empty() {
        result.push_bytes(" UNPIVOT ");
        if pivot.include_nulls {
            result.push_bytes("INCLUDE NULLS ");
        }
        result.push(b'(');
        if let [name] = pivot.unpivot_names.as_slice() {
            result.push_bytes(write_optionally_quoted(name));
        } else {
            let _ = write!(
                result,
                "({})",
                join_list(&pivot.unpivot_names, ", ", |name| write_optionally_quoted(name))
            );
        }
    } else {
        result.push_bytes(" PIVOT (");
        result.push_bytes(join_list(&pivot.aggregates, ", ", |aggregate| {
            if aggregate.alias.is_empty() {
                aggregate.to_sql_bytes()
            } else {
                format!("{aggregate} AS {}", write_optionally_quoted(&aggregate.alias))
            }
        }));
    }
    result.push_bytes(" FOR");
    for column in &pivot.pivots {
        let _ = write!(result, " {}", pivot_column_to_sql(column));
    }
    if !pivot.groups.is_empty() {
        let _ = write!(
            result,
            " GROUP BY {}",
            join_list(&pivot.groups, ", ", |name| write_optionally_quoted(name))
        );
    }
    result.push(b')');
    if !table_ref.alias.is_empty() {
        let _ = write!(result, " AS {}", write_optionally_quoted(&table_ref.alias));
        if !pivot.column_name_alias.is_empty() {
            let _ = write!(
                result,
                "({})",
                join_list(&pivot.column_name_alias, ", ", |name| write_optionally_quoted(
                    name
                ))
            );
        }
    }
    result
}

fn show_to_sql(show: &ShowRef) -> ByteString {
    let mut result = ByteString::new();
    let table_name = show.qualified_name.name();
    if show.show_type == ShowType::Show {
        result.push_bytes("SHOW ");
        if !table_name.is_empty() {
            // "SHOW name" keeps a describe fallback query, but its canonical form is the name
            result.push_bytes(show.qualified_name.to_sql(QualifiedNameToStringMode::Default));
        } else if let Some(query) = &show.query {
            let _ = write!(result, "({query})");
        }
        return result;
    }
    match show.show_type {
        ShowType::Summary => result.push_bytes("SUMMARIZE "),
        ShowType::ShowFrom => {
            result.push_bytes("SHOW TABLES FROM ");
            result.push_bytes(
                show.qualified_name
                    .parent()
                    .to_sql(QualifiedNameToStringMode::Default),
            );
        }
        _ => result.push_bytes("DESCRIBE "),
    }
    if let Some(query) = &show.query {
        let _ = write!(result, "({query})");
    } else if show.show_type == ShowType::ShowSpecial {
        // the special-form names are stored pre-quoted so the binder recognizes them
        if table_name != "__show_tables_expanded" {
            result.push_bytes(table_name);
        }
    } else if !table_name.is_empty() {
        result.push_bytes(show.qualified_name.to_sql(QualifiedNameToStringMode::Default));
    }
    result
}

impl crate::InsertStatement {
    /// DuckDB's `InsertStatement::ToString` (`InsertQueryNode::ToString` in 2.0.1).
    fn write_sql_bytes(&self, f: &mut ByteString) -> fmt::Result {
        use crate::OnConflictAction;
        let mut result = self.cte_map.to_sql();
        result.push_bytes("INSERT");
        let or_replace = self
            .on_conflict_info
            .as_ref()
            .is_some_and(|info| info.action_type == OnConflictAction::Replace);
        if or_replace {
            result.push_bytes(" OR REPLACE");
        }
        result.push_bytes(" INTO ");
        result.push_bytes(
            crate::QualifiedName::from_parts(self.catalog.clone(), &self.schema, self.table.clone())
                .to_sql(QualifiedNameToStringMode::Default),
        );
        if let Some(table_ref) = &self.table_ref
            && !table_ref.alias.is_empty()
        {
            let _ = write!(result, " AS {}", sql_identifier_bytes(&table_ref.alias));
        }
        if self.column_order == crate::InsertColumnOrder::InsertByName {
            result.push_bytes(" BY NAME");
        }
        if !self.columns.is_empty() {
            let columns = join_list(&self.columns, ", ", |column| sql_identifier_bytes(column));
            let _ = write!(result, " ({columns})");
        }
        result.push(b' ');
        if let Some(values) = self.values_list() {
            result.push_bytes(values_to_sql(values));
        } else if let Some(select) = &self.select_statement {
            result.push_bytes(select.to_sql_bytes());
        } else {
            result.push_bytes("DEFAULT VALUES");
        }
        if !or_replace && let Some(info) = &self.on_conflict_info {
            result.push_bytes(" ON CONFLICT");
            if !info.indexed_columns.is_empty() {
                let columns = join_list(&info.indexed_columns, ", ", |column| sql_identifier_bytes(column));
                let _ = write!(result, " ({columns})");
            }
            if let Some(condition) = &info.condition {
                let _ = write!(result, " WHERE {condition}");
            }
            result.push(b' ');
            result.push_bytes(match info.action_type {
                OnConflictAction::Nothing => "DO NOTHING",
                OnConflictAction::Update | OnConflictAction::Replace => "DO UPDATE",
                OnConflictAction::Throw => "",
            });
            if let Some(set_info) = &info.set_info {
                result.push(b' ');
                result.push_bytes(update_set_to_sql(set_info));
                if let Some(condition) = &set_info.condition {
                    let _ = write!(result, " WHERE {condition}");
                }
            }
        }
        if !self.returning_list.is_empty() {
            result.push_bytes(" RETURNING ");
            let columns = join_list(&self.returning_list, ", ", |expression| {
                if expression.alias.is_empty() {
                    expression.to_sql_bytes()
                } else {
                    format!("{expression} AS {}", sql_identifier_bytes(&expression.alias))
                }
            });
            result.push_bytes(&columns);
        }
        f.write_bytes(&result)
    }
}

impl crate::InsertStatement {
    /// The `VALUES` list inserted directly (`INSERT INTO tbl VALUES (...)`), if that is the
    /// source (DuckDB's `InsertStatement::GetValuesList`).
    pub fn values_list(&self) -> Option<&ExpressionListRef> {
        let select = self.select_statement.as_ref()?;
        let QueryNodeKind::Select(node) = &select.node.kind else {
            return None;
        };
        if node.where_clause.is_some()
            || node.qualify.is_some()
            || node.having.is_some()
            || !select.node.cte_map.map.is_empty()
            || !node.group_sets.is_empty()
            || node.aggregate_handling != AggregateHandling::StandardHandling
        {
            return None;
        }
        if node.select_list.len() != 1 || node.select_list[0].expression_type != ExpressionType::Star {
            return None;
        }
        match &node.from_table.kind {
            TableRefKind::ExpressionList(list) => Some(list),
            _ => None,
        }
    }
}

macro_rules! native_sql {
    ($($ty:ty),* $(,)?) => {$ (
        impl $ty {
            pub fn to_sql_bytes(&self) -> ByteString {
                let mut output = ByteString::new();
                // Native byte writers only append bytes and cannot reject UTF-8.
                let _ = self.write_sql_bytes(&mut output);
                output
            }
        }
        impl roastedduck_common::byte_format::NativeByteFormat for $ty {
            fn append_native_bytes(&self, output: &mut ByteString) { let _ = self.write_sql_bytes(output); }
        }
        impl fmt::Display for $ty {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                let bytes = self.to_sql_bytes();
                f.write_str(bytes.to_str().map_err(|_| fmt::Error)?)
            }
        }
    )*};
}
native_sql!(
    ParsedExpression,
    StarExpression,
    QualifiedColumnName,
    OrderByNode,
    SelectStatement,
    QueryNode,
    TableRef,
    crate::InsertStatement
);

fn returning_to_sql(returning_list: &[ParsedExpression]) -> ByteString {
    if returning_list.is_empty() {
        return ByteString::new();
    }
    let columns = join_list(returning_list, ", ", |expression| {
        if expression.alias.is_empty() {
            expression.to_sql_bytes()
        } else {
            format!("{expression} AS {}", sql_identifier_bytes(&expression.alias))
        }
    });
    format!(" RETURNING {columns}")
}

/// `UpdateSetInfo::ToString`.
fn update_set_to_sql(set_info: &crate::UpdateSetInfo) -> ByteString {
    let assignments: Vec<ByteString> = set_info
        .columns
        .iter()
        .zip(&set_info.expressions)
        .map(|(column, expression)| format!("{} = {expression}", sql_identifier_bytes(column)))
        .collect();
    format!("SET {}", ByteString::join(&assignments, ", "))
}

/// `UpdateQueryNode::ToString`.
fn update_to_sql(node: &QueryNode, update: &crate::UpdateQueryNode) -> ByteString {
    let mut result = node.cte_map.to_sql();
    let _ = write!(
        result,
        "UPDATE {} {}",
        update.table,
        update_set_to_sql(&update.set_info)
    );
    if let Some(from) = &update.from_table {
        let _ = write!(result, " FROM {from}");
    }
    if let Some(condition) = &update.set_info.condition {
        let _ = write!(result, " WHERE {condition}");
    }
    result.push_bytes(returning_to_sql(&update.returning_list));
    result
}

/// `DeleteQueryNode::ToString`.
fn delete_to_sql(node: &QueryNode, delete: &crate::DeleteQueryNode) -> ByteString {
    let mut result = node.cte_map.to_sql();
    let _ = write!(result, "DELETE FROM {}", delete.table);
    if !delete.using_clauses.is_empty() {
        let _ = write!(
            result,
            " USING {}",
            join_list(&delete.using_clauses, ", ", |t| format!("{t}"))
        );
    }
    if let Some(condition) = &delete.condition {
        let _ = write!(result, " WHERE {condition}");
    }
    result.push_bytes(returning_to_sql(&delete.returning_list));
    result
}

/// `MergeIntoAction::ToString`.
fn merge_action_to_sql(action: &crate::MergeIntoAction) -> ByteString {
    use crate::MergeActionType;
    let mut result = ByteString::new();
    if let Some(condition) = &action.condition {
        let _ = write!(result, " AND {condition} ");
    }
    result.push_bytes("THEN ");
    let by_name = action.column_order == crate::InsertColumnOrder::InsertByName;
    match action.action_type {
        MergeActionType::MergeUpdate => {
            result.push_bytes("UPDATE ");
            if by_name {
                result.push_bytes("BY NAME ");
            }
            if let Some(update) = &action.update_info {
                result.push_bytes(update_set_to_sql(update));
            }
        }
        MergeActionType::MergeDelete => result.push_bytes("DELETE"),
        MergeActionType::MergeInsert => {
            result.push_bytes("INSERT ");
            if by_name {
                result.push_bytes("BY NAME ");
            }
            if !action.insert_columns.is_empty() {
                let _ = write!(
                    result,
                    "({}) ",
                    join_list(&action.insert_columns, ", ", |c| sql_identifier_bytes(c))
                );
            }
            if action.expressions.is_empty() {
                result.push_bytes(if action.default_values {
                    "DEFAULT VALUES"
                } else {
                    "*"
                });
            } else {
                let _ = write!(
                    result,
                    "VALUES ({})",
                    join_list(&action.expressions, ", ", |e| format!("{e}"))
                );
            }
        }
        MergeActionType::MergeDoNothing => result.push_bytes("DO NOTHING"),
        MergeActionType::MergeError => {
            result.push_bytes("ERROR");
            if let Some(message) = action.expressions.first() {
                let _ = write!(result, " {message}");
            }
        }
    }
    result
}

/// `MergeQueryNode::ToString`.
fn merge_to_sql(node: &QueryNode, merge: &crate::MergeQueryNode) -> ByteString {
    use crate::MergeActionCondition;
    let mut result = node.cte_map.to_sql();
    let _ = write!(result, "MERGE INTO {} USING {}", merge.target, merge.source);
    if let Some(condition) = &merge.join_condition {
        let _ = write!(result, " ON {condition}");
    } else {
        let _ = write!(
            result,
            " USING ({})",
            join_list(&merge.using_columns, ", ", |c| sql_identifier_bytes(c))
        );
    }
    for (condition, actions) in merge.actions.iter() {
        let condition = match condition {
            MergeActionCondition::WhenMatched => "WHEN MATCHED",
            MergeActionCondition::WhenNotMatchedByTarget => "WHEN NOT MATCHED",
            MergeActionCondition::WhenNotMatchedBySource => "WHEN NOT MATCHED BY SOURCE",
        };
        for action in actions {
            let _ = write!(result, " {condition} {}", merge_action_to_sql(action));
        }
    }
    result.push_bytes(returning_to_sql(&merge.returning_list));
    result
}

impl crate::ExternalResourceStatement {
    /// The statement as SQL (DuckDB 2.0.1's `ExternalResourceStatement::ToString`): the type as a
    /// string literal, the name and the option keys quoted where needed.
    pub fn to_sql_bytes(&self) -> ByteString {
        let mut result = ByteString::new();
        match self.operation {
            crate::ExternalResourceOperation::Create => {
                result.push_bytes("CREATE EXTERNAL RESOURCE ");
                result.push_bytes(crate::keyword::sql_string(&self.type_name));
                if !self.name.is_empty() {
                    result.push_bytes(" AS ");
                    result.push_bytes(sql_identifier(&self.name));
                }
                if !self.options.is_empty() {
                    result.push_bytes(" (");
                    for (index, (key, value)) in self.options.iter().enumerate() {
                        if index > 0 {
                            result.push_bytes(", ");
                        }
                        result.push_bytes(sql_identifier(key));
                        result.push(b' ');
                        result.push_bytes(value.to_sql_bytes());
                    }
                    result.push(b')');
                }
            }
            crate::ExternalResourceOperation::Register => {
                result.push_bytes("REGISTER EXTERNAL RESOURCE ");
                result.push_bytes(crate::keyword::sql_string(&self.type_name));
                if !self.name.is_empty() {
                    result.push_bytes(" AS ");
                    result.push_bytes(sql_identifier(&self.name));
                }
                result.push_bytes(" FROM ");
                if let Some(handle) = &self.handle {
                    result.push_bytes(handle.to_sql_bytes());
                }
            }
            crate::ExternalResourceOperation::Destroy => {
                result.push_bytes("DESTROY EXTERNAL RESOURCE ");
                result.push_bytes(sql_identifier(&self.name));
            }
        }
        result
    }
}
