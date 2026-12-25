//! Expansion of `*` and `COLUMNS(...)` (DuckDB's `bind_star_expression.cpp`).

use roastedduck_ast::{
    ExpressionClass, ExpressionType, LambdaExpression, LambdaSyntaxType, ParsedExpression,
    ParsedExpressionKind, StarExpression,
};
use roastedduck_common::string_util::candidates_error_message_bytes;
use roastedduck_common::{ByteString, CaseInsensitiveMap, Error, Result};
use roastedduck_types::{LogicalType, LogicalTypeId, Value};

use crate::binder::{BindScope, Scope};
use crate::expression_binder::{
    ExpressionBinder, TableFunctionBinder, for_each_child, function_call, parameter_not_resolved,
};

/// What kind of star an expression contains (DuckDB's `StarExpressionType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StarExpressionType {
    None,
    Star,
    Unpacked,
}

fn is_star(expr: &ParsedExpression) -> bool {
    matches!(&expr.kind, ParsedExpressionKind::Star(star) if !star.columns)
}

fn is_columns(expr: &ParsedExpression) -> bool {
    matches!(&expr.kind, ParsedExpressionKind::Star(star) if star.columns)
}

/// The name a COLUMNS(*) list uses for a column (DuckDB's `GetColumnsStringValue`).
fn columns_string_value(expr: &ParsedExpression) -> ByteString {
    match &expr.kind {
        ParsedExpressionKind::ColumnRef(column) => column.column_names.last().cloned().unwrap_or_default(),
        _ => expr.to_sql_bytes(),
    }
}

/// `IsQualifiedStar`: `tbl.*` without EXCLUDE, REPLACE or RENAME.
fn is_qualified_star(expr: &ParsedExpression) -> bool {
    matches!(&expr.kind, ParsedExpressionKind::Star(star)
        if !star.columns
            && !star.relation_name.is_empty()
            && star.exclude_list.is_empty()
            && star.replace_list.is_empty()
            && star.rename_list.is_empty())
}

/// `Binder::IsQualifiedCountStar`: `COUNT(tbl.*)`, as an aggregate or a window function.
pub fn is_qualified_count_star(expr: &ParsedExpression) -> bool {
    let (function_name, distinct, arguments) = match &expr.kind {
        ParsedExpressionKind::Function(function) => {
            (function.function_name(), function.distinct, &function.arguments)
        }
        ParsedExpressionKind::Window(window) => (window.function_name(), window.distinct, &window.arguments),
        _ => return false,
    };
    function_name.eq_ignore_ascii_case("count")
        && !distinct
        && arguments.len() == 1
        && is_qualified_star(&arguments[0].expression)
}

/// `GetCountStarArgument`. A visible virtual row ID distinguishes a real
/// all-NULL row from padding. Without one, test the row's visible columns.
fn count_star_argument(
    binder: &crate::binder::Binder,
    star: &StarExpression,
    location: roastedduck_common::QueryLocation,
) -> Result<Option<ParsedExpression>> {
    use crate::binder::{BindingAlias, BindingKind};
    use crate::operator::COLUMN_IDENTIFIER_ROW_ID;

    let context = &binder.bind_context;
    if context.bindings().is_empty() {
        // Verifying a macro definition, before a table is in scope.
        return Ok(None);
    }
    let binding = match context.binding_index_for(&BindingAlias::new(&star.relation_name))? {
        Ok(index) => &context.bindings()[index],
        Err(error) => {
            // A qualified star can also refer to a struct column.
            let Some(binding) = context.matching_binding(&star.relation_name, location)? else {
                return Err(error.with_location(location));
            };
            return Ok(binding.null_extended.then(|| {
                ParsedExpression::column_ref([binding.alias_name().clone(), star.relation_name.clone()])
            }));
        }
    };
    if !binding.null_extended {
        return Ok(None);
    }
    if let BindingKind::Table { virtual_columns, .. } = &binding.kind
        && let Some((_, name, _)) = virtual_columns
            .iter()
            .find(|(id, _, _)| *id == COLUMN_IDENTIFIER_ROW_ID)
        && binding.binding_index(name) == Some(COLUMN_IDENTIFIER_ROW_ID)
    {
        return Ok(Some(ParsedExpression::column_ref([binding.alias_name().clone(), name.clone()])));
    }
    let columns = context.generate_all_column_expressions(star, binder.binding_mode())?;
    let children = columns
        .into_iter()
        .map(|column| ParsedExpression::operator(ExpressionType::OperatorIsNotNull, vec![column]))
        .collect();
    let present = ParsedExpression::new(
        ExpressionType::ConjunctionOr,
        ParsedExpressionKind::Conjunction(roastedduck_ast::ConjunctionExpression { children }),
    );
    Ok(Some(ParsedExpression::new(
        ExpressionType::CaseExpr,
        ParsedExpressionKind::Case(roastedduck_ast::CaseExpression {
            case_checks: vec![roastedduck_ast::CaseCheck {
                when_expr: Box::new(present),
                then_expr: Box::new(ParsedExpression::constant(Value::bigint(1))),
            }],
            else_expr: Box::new(ParsedExpression::constant(Value::null(LogicalType::SQLNULL))),
        }),
    )))
}

/// Count every row of tbl except those introduced by NULL extension.
pub fn try_rewrite_qualified_count_star(
    binder: &crate::binder::Binder,
    expr: &ParsedExpression,
) -> Result<Option<ParsedExpression>> {
    if !is_qualified_count_star(expr) {
        return Ok(None);
    }
    let mut result = expr.clone();
    if result.alias.is_empty() {
        result.alias = expr.to_sql_bytes();
    }
    let arguments = match &mut result.kind {
        ParsedExpressionKind::Function(function) => &mut function.arguments,
        ParsedExpressionKind::Window(window) => &mut window.arguments,
        _ => return Ok(None),
    };
    let ParsedExpressionKind::Star(star) = &arguments[0].expression.kind else {
        return Ok(None);
    };
    if let Some(column) = count_star_argument(binder, star, expr.location())? {
        arguments[0] = roastedduck_ast::FunctionArgument::new(column);
    } else {
        arguments.clear();
    }
    Ok(Some(result))
}

/// Finds the star of `expr` (DuckDB's `FindStarExpression`); a `*` inside COLUMNS is
/// replaced by the list of column names.
pub fn find_star_expression(
    scope: &mut BindScope<'_>,
    expr: &mut ParsedExpression,
    star: &mut Option<(StarExpression, roastedduck_common::QueryLocation)>,
    is_root: bool,
    in_columns: bool,
) -> Result<StarExpressionType> {
    if expr.expression_type == ExpressionType::OperatorUnpack {
        let ParsedExpressionKind::Operator(operator) = &mut expr.kind else {
            return Err(Error::internal("UNPACK without children"));
        };
        let result = match operator.children.first_mut() {
            Some(child) => find_star_expression(scope, child, star, is_root, in_columns)?,
            None => StarExpressionType::None,
        };
        if result != StarExpressionType::Star {
            return Err(Error::binder(
                "UNPACK can only be used in combination with a STAR (*) expression or COLUMNS expression",
            ));
        }
        return Ok(StarExpressionType::Unpacked);
    }
    let mut in_columns = in_columns;
    let mut has_star = StarExpressionType::None;
    if let ParsedExpressionKind::Star(current) = &expr.kind {
        if !current.columns {
            if is_root {
                *star = Some(((**current).clone(), expr.location()));
                return Ok(StarExpressionType::Star);
            }
            if !in_columns {
                return Err(Error::binder(
                    "STAR expression is only allowed as the root element of an expression. Use COLUMNS(*) instead.",
                ));
            }
            if !current.replace_list.is_empty() {
                return Err(Error::binder(
                    "STAR expression with REPLACE list is only allowed as the root element of COLUMNS",
                ));
            }
            if !current.rename_list.is_empty() {
                return Err(Error::binder(
                    "STAR expression with RENAME list is only allowed as the root element of COLUMNS",
                ));
            }
            let list = generate_star_expressions(scope, current)?;
            let values = list
                .iter()
                .map(|e| Value::try_varchar(&columns_string_value(e)))
                .collect::<Result<Vec<_>>>()?;
            *expr = ParsedExpression::constant(Value::list(LogicalType::VARCHAR, values));
            return Ok(StarExpressionType::Star);
        }
        if in_columns {
            return Err(Error::binder(
                "COLUMNS expression is not allowed inside another COLUMNS expression",
            ));
        }
        in_columns = true;
        if let Some((existing, _)) = star {
            if !stars_equal(existing, current) {
                return Err(Error::binder(
                    "Multiple different STAR/COLUMNS in the same expression are not supported",
                )
                .with_location(expr.location()));
            }
            return Ok(StarExpressionType::Star);
        }
        *star = Some(((**current).clone(), expr.location()));
        has_star = StarExpressionType::Star;
    }
    let found_here = has_star == StarExpressionType::Star;
    // the star of COUNT(tbl.*) is rewritten when the aggregate is bound
    let count_star = is_qualified_count_star(expr);
    for_each_child(expr, &mut |child| {
        if count_star && is_qualified_star(child) {
            return Ok(());
        }
        let result = find_star_expression(scope, child, star, false, in_columns)?;
        if result != StarExpressionType::None {
            has_star = result;
        }
        Ok(())
    })?;
    // DuckDB keeps a pointer to the COLUMNS star, so a `*` replaced inside its expression
    // (e.g. `COLUMNS(lambda c: ...)`, i.e. `list_filter(*, ...)`) is seen by the caller.
    if found_here && let ParsedExpressionKind::Star(current) = &expr.kind {
        *star = Some(((**current).clone(), expr.location()));
    }
    Ok(has_star)
}

/// `StarExpression::Equals`: aliases and query locations are ignored.
fn stars_equal(left: &StarExpression, right: &StarExpression) -> bool {
    let wrap = |star: &StarExpression| {
        ParsedExpression::new(
            ExpressionType::Star,
            ParsedExpressionKind::Star(Box::new(star.clone())),
        )
    };
    crate::parsed_equality::parsed_equals(&wrap(left), &wrap(right))
}

/// Replaces the star in `expr` by `replacement` (DuckDB's `ReplaceStarExpression`).
fn replace_star_expression(expr: &mut ParsedExpression, replacement: &ParsedExpression) -> Result<()> {
    if is_star(expr) || is_columns(expr) {
        let alias = std::mem::take(&mut expr.alias);
        *expr = replacement.clone();
        if !alias.is_empty() {
            expr.alias = alias;
        }
        return Ok(());
    }
    for_each_child(expr, &mut |child| replace_star_expression(child, replacement))
}

/// DuckDB's `ReplaceColumnsAlias`: `\0` is the column name, `\n` a regex group.
fn replace_columns_alias(
    alias: &[u8],
    column_name: &[u8],
    regex: Option<&regex::bytes::Regex>,
) -> Result<ByteString> {
    let mut result = ByteString::new();
    let mut bytes = alias.iter().copied();
    while let Some(c) = bytes.next() {
        if c != b'\\' {
            result.push(c);
            continue;
        }
        let Some(code) = bytes.next() else {
            return Err(Error::binder(roastedduck_common::byte_format!(
                "Unterminated backslash in COLUMNS(*) \"{alias}\" alias. Backslashes must either be escaped or followed by a number"
            )));
        };
        match code {
            b'\\' => result.push(b'\\'),
            b'0' => result.push_bytes(column_name),
            b'1'..=b'9' => {
                let Some(regex) = regex else {
                    return Err(Error::binder(
                        "Only the backslash escape code \\0 can be used when no regex is supplied to COLUMNS(*)",
                    ));
                };
                let group = usize::from(code - b'0');
                if let Some(captures) = regex.captures(column_name)
                    && let Some(matched) = captures.get(group)
                {
                    result.push_bytes(matched.as_bytes());
                }
            }
            _ => {
                return Err(Error::binder(roastedduck_common::byte_format!(
                    "Invalid backslash code in COLUMNS(*) \"{alias}\" alias. Backslashes must either be escaped or followed by a number"
                )));
            }
        }
    }
    Ok(result)
}

/// Rewrites `* LIKE 'pattern'` into `COLUMNS(list_filter(*, x -> x LIKE 'pattern'))`
/// (DuckDB's `TryTransformStarLike`).
fn try_transform_star_like(root: &mut ParsedExpression) -> Result<()> {
    const SUPPORTED: [&str; 12] = [
        "~~",
        "!~~",
        "~~~",
        "!~~~",
        "~~*",
        "!~~*",
        "regexp_full_match",
        "regexp_matches",
        "not_like_escape",
        "ilike_escape",
        "not_ilike_escape",
        "like_escape",
    ];
    let inverse = root.expression_type == ExpressionType::OperatorNot;
    let location = root.location();
    let target: &mut ParsedExpression = if inverse {
        match &mut root.kind {
            ParsedExpressionKind::Operator(operator) => match operator.children.first_mut() {
                Some(child) => child,
                None => return Ok(()),
            },
            _ => return Ok(()),
        }
    } else {
        root
    };
    let ParsedExpressionKind::Function(function) = &mut target.kind else {
        return Ok(());
    };
    if !(2..=3).contains(&function.arguments.len()) {
        return Ok(());
    }
    let ParsedExpressionKind::Star(star) = &function.arguments[0].expression.kind else {
        return Ok(());
    };
    if star.columns {
        return Ok(());
    }
    if !SUPPORTED
        .iter()
        .any(|name| name.as_bytes() == function.function_name().clone().as_bytes())
    {
        return Err(Error::binder(roastedduck_common::byte_format!(
            "Function \"{}\" cannot be applied to a star expression",
            function.function_name().clone()
        ))
        .with_location(location));
    }
    if function.arguments[1].expression.expression_class() != ExpressionClass::Constant {
        return Err(
            Error::binder("Pattern applied to a star expression must be a constant").with_location(location),
        );
    }
    if !star.rename_list.is_empty() {
        return Err(
            Error::binder("Rename list cannot be combined with a filtering operation")
                .with_location(location),
        );
    }
    if !star.replace_list.is_empty() {
        return Err(
            Error::binder("Replace list cannot be combined with a filtering operation")
                .with_location(location),
        );
    }
    let star = (**star).clone();
    let original_alias = root.alias.clone();
    let star_expr = std::mem::replace(
        &mut *function_child(root, inverse)?.arguments[0].expression,
        ParsedExpression::column_ref(["__lambda_col"]),
    );
    let regex_shortcut = !inverse
        && function_child(root, inverse)?.function_name().clone() == "regexp_full_match"
        && function_child(root, inverse)?.arguments.len() == 2
        && star.exclude_list.is_empty();
    let child_expr = if regex_shortcut {
        // `* SIMILAR TO 'regex'` matches the whole name, COLUMNS any part of it.
        anchored_pattern(*function_child(root, inverse)?.arguments.remove(1).expression)?
    } else {
        let body = std::mem::replace(
            root,
            ParsedExpression::constant(Value::null(LogicalType::SQLNULL)),
        );
        let lambda = ParsedExpression::new(
            ExpressionType::Lambda,
            ParsedExpressionKind::Lambda(LambdaExpression {
                lhs: Box::new(ParsedExpression::column_ref(["__lambda_col"])),
                expr: Box::new(body),
                syntax_type: LambdaSyntaxType::SingleArrowStorage,
            }),
        );
        function_call("list_filter", vec![star_expr, lambda])
    };
    let mut columns = StarExpression {
        relation_name: star.relation_name,
        exclude_list: Vec::new(),
        replace_list: CaseInsensitiveMap::default(),
        rename_list: roastedduck_common::OrderedMap::default(),
        columns: true,
        expr: Some(Box::new(child_expr)),
    };
    if regex_shortcut {
        columns.exclude_list = star.exclude_list;
    }
    *root = ParsedExpression::new(
        ExpressionType::Star,
        ParsedExpressionKind::Star(Box::new(columns)),
    )
    .with_alias(original_alias);
    Ok(())
}

/// The constant regular expression `pattern` as `^(?:pattern)$`.
fn anchored_pattern(pattern: ParsedExpression) -> Result<ParsedExpression> {
    let text = |text: &str| ParsedExpression::constant(Value::varchar(text));
    if let ParsedExpressionKind::Constant(constant) = &pattern.kind {
        let value = constant.value()?;
        if value.logical_type().id() == LogicalTypeId::Varchar
            && let Some(literal) = value.as_bytes()
        {
            let anchored = roastedduck_common::byte_format!("^(?:{literal})$");
            return Ok(ParsedExpression::constant(Value::try_varchar(anchored.as_bytes())?));
        }
    }
    let prefixed = function_call("||", vec![text("^(?:"), pattern]);
    Ok(function_call("||", vec![prefixed, text(")$")]))
}

fn function_child(
    root: &mut ParsedExpression,
    inverse: bool,
) -> Result<&mut roastedduck_ast::FunctionExpression> {
    let target = if inverse {
        match &mut root.kind {
            ParsedExpressionKind::Operator(operator) => operator.children.first_mut(),
            _ => None,
        }
    } else {
        Some(root)
    };
    match target.map(|target| &mut target.kind) {
        Some(ParsedExpressionKind::Function(function)) => Ok(function),
        _ => Err(Error::internal("star LIKE rewrite lost its function")),
    }
}

/// The column reference behind an expanded star entry (DuckDB's `GetResolvedColumnExpression`).
pub(crate) fn resolved_column_name(expr: &ParsedExpression) -> Option<roastedduck_common::ByteString> {
    match &expr.kind {
        ParsedExpressionKind::ColumnRef(column) => column.column_names.last().cloned(),
        ParsedExpressionKind::Operator(operator)
            if expr.expression_type == ExpressionType::OperatorCoalesce =>
        {
            operator.children.first().and_then(resolved_column_name)
        }
        _ => None,
    }
}

/// Expands the star in `expr`, if any, into `new_select_list` (DuckDB's
/// `ExpandStarExpression`).
/// The column references `*` / `t.*` / `struct.*` expands to (DuckDB's
/// `GenerateAllColumnExpressions`): `t.*` naming no binding of this level expands the nearest
/// enclosing level that has `t`, and expression binding then resolves the correlation depth
/// of the references, as for explicit qualified columns (`NEW.*` in a row trigger body,
/// `l.*` of an outer LATERAL side).
fn generate_star_expressions(
    scope: &mut BindScope<'_>,
    star: &StarExpression,
) -> Result<Vec<ParsedExpression>> {
    if !star.relation_name.is_empty()
        && !scope.bind_context.star_relation_exists(&star.relation_name)?
        && let Some(list) = generate_in_enclosing_scope(scope.outer_mut(), star)
    {
        return list;
    }
    scope
        .bind_context
        .generate_all_column_expressions(star, scope.binder.binding_mode())
}

/// Expands `star` at the nearest of the enclosing levels that has its relation.
fn generate_in_enclosing_scope(
    level: Option<&mut dyn Scope>,
    star: &StarExpression,
) -> Option<Result<Vec<ParsedExpression>>> {
    let (binder, outer) = level?.parts();
    match binder.bind_context.star_relation_exists(&star.relation_name) {
        Err(error) => Some(Err(error)),
        Ok(true) => Some(
            binder
                .bind_context
                .generate_all_column_expressions(star, binder.binding_mode()),
        ),
        Ok(false) => generate_in_enclosing_scope(outer, star),
    }
}

pub fn expand_star_expression(
    scope: &mut BindScope<'_>,
    mut expr: ParsedExpression,
    new_select_list: &mut Vec<ParsedExpression>,
) -> Result<()> {
    try_transform_star_like(&mut expr)?;
    let mut star = None;
    let star_type = find_star_expression(scope, &mut expr, &mut star, true, false)?;
    let Some((star, star_location)) = star.filter(|_| star_type != StarExpressionType::None) else {
        new_select_list.push(expr);
        return Ok(());
    };
    let mut star_list = generate_star_expressions(scope, &star)?;
    let mut regex = None;
    if let Some(columns_expr) = &star.expr {
        let mut child = (**columns_expr).clone();
        let value = {
            let mut binder = {
                let (inner, outer) = scope.split();
                TableFunctionBinder::new(inner, outer, "", "COLUMNS expression")
            };
            let result = binder.bind(&mut child, true)?;
            if !result.is_foldable() {
                if result.has_parameter() {
                    return Err(parameter_not_resolved());
                }
                return Err(Error::binder("Unsupported expression in COLUMNS"));
            }
            scope.context.evaluator.evaluate_scalar(&result)?
        };
        match value.logical_type().id() {
            LogicalTypeId::Varchar => {
                if value.is_null() {
                    return Err(Error::binder("COLUMNS does not support NULL as regex argument"));
                }
                let pattern = value.to_varchar()?;
                let compiled = regex::bytes::Regex::new(&pattern).map_err(|error| {
                    Error::binder(format!("Failed to compile regex \"{pattern}\": {error}"))
                        .with_location(star_location)
                })?;
                let mut candidates = Vec::new();
                let mut new_list = Vec::new();
                for expanded in star_list {
                    let Some(name) = resolved_column_name(&expanded) else {
                        continue;
                    };
                    if compiled.is_match(&name) {
                        new_list.push(expanded);
                    } else {
                        candidates.push(name);
                    }
                }
                if new_list.is_empty() {
                    let suggestion = if candidates.is_empty() {
                        ByteString::new()
                    } else {
                        roastedduck_common::byte_format!(
                            "\n{}",
                            candidates_error_message_bytes(&candidates, pattern.as_bytes(), b"Did you mean")
                        )
                    };
                    return Err(Error::binder(roastedduck_common::byte_format!(
                        "No matching columns found that match regex \"{pattern}\"{suggestion}"
                    ))
                    .with_location(star_location));
                }
                star_list = new_list;
                regex = Some(compiled);
            }
            LogicalTypeId::List
                if value.logical_type().child_type().map(LogicalType::id) == Some(LogicalTypeId::Varchar) =>
            {
                let children = value.children().unwrap_or_default();
                if value.is_null() || children.is_empty() {
                    return Err(Error::binder(format!(
                        "Star expression \"{star}\" resulted in an empty set of columns"
                    ))
                    .with_location(star_location));
                }
                let mut selected: Vec<(ByteString, bool)> = Vec::new();
                for child in children {
                    if child.is_null() {
                        return Err(Error::binder(
                            "Columns expression does not support NULL input parameters",
                        )
                        .with_location(star_location));
                    }
                    let name = child.to_varchar_bytes()?;
                    if !selected
                        .iter()
                        .any(|(existing, _)| existing.eq_ignore_ascii_case(&name))
                    {
                        selected.push((name, false));
                    }
                }
                let mut new_list = Vec::new();
                for expanded in star_list {
                    let name = columns_string_value(&expanded);
                    if let Some(entry) = selected.iter_mut().find(|(n, _)| n.eq_ignore_ascii_case(&name)) {
                        entry.1 = true;
                        new_list.push(expanded);
                    }
                }
                if let Some((name, _)) = selected.iter().find(|(_, found)| !found) {
                    return Err(Error::binder(roastedduck_common::byte_format!(
                        "Column \"{name}\" was selected but was not found in the FROM clause"
                    )));
                }
                star_list = new_list;
            }
            _ => {
                return Err(Error::binder(
                    "COLUMNS expects either a VARCHAR argument (regex) or a LIST of VARCHAR (list of columns)",
                )
                .with_location(star_location));
            }
        }
    }
    if star_type == StarExpressionType::Unpacked {
        if expr.expression_type == ExpressionType::OperatorUnpack {
            return Err(Error::binder(
                "*COLUMNS not allowed at the root level, use COLUMNS instead",
            ));
        }
        replace_unpacked_star_expression(&mut expr, &star_list, &star, regex.as_ref())?;
        new_select_list.push(expr);
        return Ok(());
    }
    for replacement in &star_list {
        let mut new_expr = expr.clone();
        replace_star_expression(&mut new_expr, replacement)?;
        if star.columns
            && let Some(column) = resolved_column_name(replacement)
        {
            new_expr.alias = if new_expr.alias.is_empty() {
                column
            } else {
                replace_columns_alias(&new_expr.alias, &column, regex.as_ref())?
            };
        }
        new_select_list.push(new_expr);
    }
    Ok(())
}

/// The expressions an unpacked `*COLUMNS(...)` argument stands for (DuckDB's `AddChild`
/// in `bind_unpacked_star_expression.cpp`); other arguments are kept.
fn add_unpacked_child(
    child: ParsedExpression,
    new_children: &mut Vec<ParsedExpression>,
    star_list: &[ParsedExpression],
    star: &StarExpression,
    regex: Option<&regex::bytes::Regex>,
) -> Result<()> {
    if child.expression_type != ExpressionType::OperatorUnpack {
        new_children.push(child);
        return Ok(());
    }
    let ParsedExpressionKind::Operator(operator) = child.kind else {
        return Err(Error::internal("UNPACK without children"));
    };
    let unpack_child = operator
        .children
        .into_iter()
        .next()
        .ok_or_else(|| Error::internal("UNPACK without children"))?;
    for replacement in star_list {
        let mut new_expr = unpack_child.clone();
        replace_star_expression(&mut new_expr, replacement)?;
        if star.columns
            && let Some(column) = resolved_column_name(replacement)
        {
            new_expr.alias = if new_expr.alias.is_empty() {
                column
            } else {
                replace_columns_alias(&new_expr.alias, &column, regex)?
            };
        }
        new_children.push(new_expr);
    }
    Ok(())
}

/// Expands `*COLUMNS(...)` arguments of functions and of COALESCE/IN in place (DuckDB's
/// `Binder::ReplaceUnpackedStarExpression`).
fn replace_unpacked_star_expression(
    expr: &mut ParsedExpression,
    star_list: &[ParsedExpression],
    star: &StarExpression,
    regex: Option<&regex::bytes::Regex>,
) -> Result<()> {
    let expression_type = expr.expression_type;
    match &mut expr.kind {
        ParsedExpressionKind::Function(function) => {
            let mut new_children = Vec::with_capacity(function.arguments.len());
            for child in std::mem::take(&mut function.arguments) {
                add_unpacked_child(*child.expression, &mut new_children, star_list, star, regex)?;
            }
            function.arguments = new_children
                .into_iter()
                .map(roastedduck_ast::FunctionArgument::new)
                .collect();
            let orders = &mut function.order_bys.orders;
            if !orders.is_empty() {
                let mut new_orders = Vec::with_capacity(orders.len());
                for order in orders.iter() {
                    add_unpacked_child(
                        (*order.expression).clone(),
                        &mut new_orders,
                        star_list,
                        star,
                        regex,
                    )?;
                }
                if new_orders.len() != orders.len() {
                    return Err(Error::not_implemented(
                        "*COLUMNS(...) is not supported in the order expression",
                    ));
                }
                for (order, expression) in orders.iter_mut().zip(new_orders) {
                    *order.expression = expression;
                }
            }
        }
        ParsedExpressionKind::Operator(operator) => {
            if expression_type == ExpressionType::OperatorUnpack {
                return Err(Error::binder("*COLUMNS() can not be used in this place"));
            }
            if !matches!(
                expression_type,
                ExpressionType::OperatorCoalesce | ExpressionType::CompareIn | ExpressionType::CompareNotIn
            ) {
                return Err(Error::binder(format!(
                    "*COLUMNS() can not be used together with the '{}' operator",
                    expression_type.name()
                )));
            }
            let mut new_children = Vec::with_capacity(operator.children.len());
            for child in std::mem::take(&mut operator.children) {
                if star_list.is_empty() && child.expression_type == ExpressionType::OperatorUnpack {
                    return Err(Error::binder(
                        "*COLUMNS() expanded to zero columns, which is not supported in this place",
                    ));
                }
                add_unpacked_child(child, &mut new_children, star_list, star, regex)?;
            }
            operator.children = new_children;
        }
        _ => {}
    }
    for_each_child(expr, &mut |child| {
        replace_unpacked_star_expression(child, star_list, star, regex)
    })
}
