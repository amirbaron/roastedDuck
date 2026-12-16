//! The operator precedence levels of the expression grammar (DuckDB 2.0.1's
//! `transform_expression.cpp`, from `LogicalOrExpression` down to `BaseExpression`).
//!
//! Every level is `Operand Tail*` and collapsible: without a tail the matcher hands out the
//! operand's result, so these transforms only run when a level has tails. The tails are
//! read from the level's parse result directly; the expressions an operator creates are
//! built in the transform of the rule DuckDB builds them in, so they get that rule's
//! location (`SetResultLocation`).

use super::expression::{lambda_expression, subquery_expression};
use super::prelude::*;
use crate::build;

/// A placeholder for the operand an enclosing rule fills in (DuckDB passes `nullptr`).
fn operand_placeholder() -> ParsedExpression {
    ParsedExpression::constant(Value::default())
}

/// `FunctionExpression(name, children)` with `is_operator` set.
pub(super) fn operator_function(name: &str, children: Vec<ParsedExpression>) -> ParsedExpression {
    let mut function = build::function(name, children);
    if let ParsedExpressionKind::Function(inner) = &mut function.kind {
        inner.is_operator = true;
    }
    function
}

/// `TransformOperatorFunction`: an operator named `operator` or `schema.operator`.
fn transform_operator_function(operator: &str, children: Vec<ParsedExpression>) -> Result<ParsedExpression> {
    let parts: Vec<&str> = operator.split('.').collect();
    let (schema, name) = match parts.as_slice() {
        [name] => ("", *name),
        [schema, name] => (*schema, *name),
        _ => {
            return Err(Error::parser(
                "Too many identifiers found, expected schema.operator or operator",
            ));
        }
    };
    let mut function = build::function_full(
        String::new(),
        &SchemaKey::new(schema),
        name,
        children,
        None,
        OrderModifier { orders: Vec::new() },
        false,
        true,
        false,
    );
    if let ParsedExpressionKind::Function(inner) = &mut function.kind {
        inner.is_operator = true;
    }
    Ok(function)
}

/// The tails of a `Operand Tail*` level: the `Tail` lists.
fn tails(list: List<'_>, index: usize) -> Result<Vec<&ParseResult>> {
    match list.optional(index)? {
        Some(repeat) => Ok(repeat.repeat()?.iter().map(AsRef::as_ref).collect()),
        None => Ok(Vec::new()),
    }
}

/// The keyword of a choice of keywords (`Choice<Keyword>`).
fn choice_keyword(parse_result: &ParseResult) -> Result<String> {
    Ok(parse_result.list()?.choice(0)?.keyword_text()?.to_owned())
}

/// How a `BETWEEN`/`IN`/`LIKE` predicate applies to its operand (DuckDB's
/// `BetweenInLikeOperator`).
struct BetweenInLikeOperator {
    has_not: bool,
    expression: ParsedExpression,
    casts: Vec<ParsedExpression>,
}

/// An operator of the `OtherOperatorExpression` level (DuckDB's `ParsedOperator`).
#[derive(Default)]
struct ParsedOperator {
    name: String,
    is_any_all: bool,
    is_any: bool,
}

/// One link of a `->` / `->>` chain (DuckDB's `ArrowChainLink`).
struct ArrowChainLink {
    is_double_arrow: bool,
    expression: ParsedExpression,
}

/// A tail of the `OtherOperatorExpression` level (DuckDB's `OtherOperatorTail`).
struct OtherOperatorTail {
    op: ParsedOperator,
    expression: ParsedExpression,
    is_subquery: bool,
    is_arrow: bool,
    arrow_chain: Vec<ArrowChainLink>,
}

/// A tail of `IsExpression` (DuckDB's `IsExpressionTail`).
enum IsExpressionTail {
    Test(ParsedExpression),
    Distinct(ExpressionType, ParsedExpression),
    Comparison(ExpressionType, ParsedExpression),
    Other(OtherOperatorTail),
    Cast(ParsedExpression),
}

impl IsExpressionTail {
    const fn kind(&self) -> u8 {
        match self {
            Self::Test(_) => 0,
            Self::Distinct(..) => 1,
            Self::Comparison(..) => 2,
            Self::Other(_) => 3,
            Self::Cast(_) => 4,
        }
    }
}

/// `ApplyIsTest`: `IS [NOT] TRUE/FALSE` compares the operand cast to BOOLEAN, `IS [NOT]
/// NULL` takes it as the operator's first child.
fn apply_is_test(expr: ParsedExpression, mut test: ParsedExpression) -> Result<ParsedExpression> {
    match &mut test.kind {
        ParsedExpressionKind::Comparison(comparison) => {
            *comparison.left = build::cast(&LogicalType::BOOLEAN, expr, false);
        }
        ParsedExpressionKind::Operator(operator) => {
            if operator.children.first().is_some_and(is_placeholder) {
                operator.children[0] = expr;
            } else {
                operator.children.insert(0, expr);
            }
        }
        _ => {
            return Err(Error::internal(format!(
                "Unexpected expression encountered in IsExpression: {:?}",
                test.expression_class()
            )));
        }
    }
    Ok(test)
}

/// Whether `expr` is the operand placeholder.
fn is_placeholder(expr: &ParsedExpression) -> bool {
    matches!(&expr.kind, ParsedExpressionKind::Constant(constant) if constant.literal.is_null())
        && expr.query_location.is_none()
        && expr.alias.is_empty()
}

/// `ApplyCastOperator`.
fn apply_cast_operator(expr: ParsedExpression, mut cast: ParsedExpression) -> Result<ParsedExpression> {
    let ParsedExpressionKind::Cast(inner) = &mut cast.kind else {
        return Err(Error::internal("Expected a cast operator"));
    };
    *inner.child = expr;
    Ok(cast)
}

/// `TryNegateLikeFunction`: `NOT LIKE` and `NOT ILIKE` have operators of their own.
fn try_negate_like_function(name: &mut String) -> bool {
    match name.as_str() {
        "~~" => {
            "!~~".clone_into(name);
            true
        }
        "~~*" => {
            "!~~*".clone_into(name);
            true
        }
        _ => false,
    }
}

/// `TryRemoveRegexOperatorNegation`.
fn try_remove_regex_operator_negation(name: &mut String) -> bool {
    match name.as_str() {
        "!regexp_matches" => {
            "regexp_matches".clone_into(name);
            true
        }
        "!regexp_full_match" => {
            "regexp_full_match".clone_into(name);
            true
        }
        _ => false,
    }
}

/// `IsRegexMatchFunctionName`.
fn is_regex_match_function_name(name: &str) -> bool {
    let name = name.strip_prefix('!').unwrap_or(name);
    name == "regexp_matches" || name == "regexp_full_match"
}

/// `TryRemoveRegexCaseInsensitiveSuffix`.
fn try_remove_regex_case_insensitive_suffix(name: &mut String) -> bool {
    match name.strip_suffix("__case_insensitive") {
        Some(stripped) => {
            *name = stripped.to_owned();
            true
        }
        None => false,
    }
}

/// `MakeListContains`.
fn make_list_contains(list: ParsedExpression, value: bool) -> ParsedExpression {
    build::function(
        "list_contains",
        vec![list, ParsedExpression::constant(Value::boolean(value))],
    )
}

/// `MakeListHasNull`: `len(list_filter(list, __regex_match -> __regex_match IS NULL)) > 0`.
fn make_list_has_null(list: ParsedExpression) -> ParsedExpression {
    let is_null = ParsedExpression::operator(
        ExpressionType::OperatorIsNull,
        vec![build::column_ref(vec!["__regex_match"])],
    );
    let lambda = lambda_expression(
        build::column_ref(vec!["__regex_match"]),
        is_null,
        LambdaSyntaxType::LambdaKeyword,
    );
    let null_matches = build::function("list_filter", vec![list, lambda]);
    let null_count = build::function("len", vec![null_matches]);
    build::comparison(
        ExpressionType::CompareGreaterthan,
        null_count,
        ParsedExpression::constant(Value::integer(0)),
    )
}

/// `TransformRegexAnyAllList`: `x ~ ANY (list)` matches the patterns of the list one by one.
fn transform_regex_any_all_list(
    left: ParsedExpression,
    right: ParsedExpression,
    function_name: &str,
    negated: bool,
    case_insensitive: bool,
    is_any: bool,
) -> ParsedExpression {
    let mut regex_children = vec![left, build::column_ref(vec!["__regex_pattern"])];
    if case_insensitive {
        regex_children.push(build::varchar_constant("i"));
    }
    let mut regex_match = build::function(function_name, regex_children);
    if negated {
        regex_match = ParsedExpression::operator(ExpressionType::OperatorNot, vec![regex_match]);
    }
    let lambda = lambda_expression(
        build::column_ref(vec!["__regex_pattern"]),
        regex_match,
        LambdaSyntaxType::LambdaKeyword,
    );
    let match_list = build::function("list_transform", vec![right, lambda]);
    let checks = vec![
        CaseCheck {
            when_expr: Box::new(make_list_contains(match_list.clone(), is_any)),
            then_expr: Box::new(ParsedExpression::constant(Value::boolean(is_any))),
        },
        CaseCheck {
            when_expr: Box::new(make_list_has_null(match_list)),
            then_expr: Box::new(ParsedExpression::constant(Value::default())),
        },
    ];
    build::case_expression(checks, ParsedExpression::constant(Value::boolean(!is_any)))
}

/// `ApplyBetweenInLikeOperator`.
fn apply_between_in_like_operator(
    expr: ParsedExpression,
    predicate: BetweenInLikeOperator,
) -> ParsedExpression {
    let mut predicate_expr = predicate.expression;
    let has_not = predicate.has_not;
    let not = |expr: ParsedExpression| ParsedExpression::operator(ExpressionType::OperatorNot, vec![expr]);
    match &mut predicate_expr.kind {
        ParsedExpressionKind::Between(between) => {
            *between.input = expr;
        }
        ParsedExpressionKind::Function(function) => {
            if function.function_name().as_bytes() == b"contains" {
                function.arguments.push(FunctionArgument::from_child(expr));
            } else {
                function.arguments.insert(0, FunctionArgument::from_child(expr));
            }
            let mut name = String::from_utf8_lossy(function.function_name().as_bytes()).into_owned();
            let regex_negated = try_remove_regex_operator_negation(&mut name);
            let negated_like = has_not && !regex_negated && try_negate_like_function(&mut name);
            function.set_function_name(name);
            if (has_not && !regex_negated && !negated_like) || (!has_not && regex_negated) {
                return not(predicate_expr);
            }
            return predicate_expr;
        }
        ParsedExpressionKind::Operator(operator) => {
            operator.children.insert(0, expr);
        }
        ParsedExpressionKind::Subquery(subquery) => {
            subquery.child = Some(Box::new(expr));
        }
        _ => return expr,
    }
    if has_not { not(predicate_expr) } else { predicate_expr }
}

impl PegTransformer {
    /// `StackCheck(extra)`: chains as long as `max_expression_depth` are rejected. A chain
    /// nests its expressions `extra` levels below the current one.
    pub(super) fn stack_check(&mut self, extra: usize) -> Result<()> {
        self.deepest_expression = self
            .deepest_expression
            .max(self.expression_depth.saturating_add(extra as u64));
        if extra as u64 >= self.options.max_expression_depth {
            return Err(Error::parser(format!(
                "Max expression depth limit of {} exceeded. Use \"SET max_expression_depth TO x\" to increase the \
                 maximum expression depth.",
                self.options.max_expression_depth
            )));
        }
        Ok(())
    }

    /// The conjunction of `Operand (Keyword Operand)*` (`FoldConjunctionExpression`).
    fn fold_conjunction(&mut self, parse_result: &ParseResult, conjunction: ExpressionType) -> Result<ParsedExpression> {
        let list = parse_result.list()?;
        let mut expr: ParsedExpression = self.transform_child(list, 0)?;
        let tails = tails(list, 1)?;
        if tails.is_empty() {
            return Ok(expr);
        }
        self.stack_check(1)?;
        for tail in tails {
            let right: ParsedExpression = self.transform_child(tail.list()?, 1)?;
            expr = build::conjunction(conjunction, expr, right);
        }
        Ok(expr)
    }

    /// `TransformLogicalOrExpression` and `TransformColDefOrExpr`.
    pub(super) fn transform_logical_or_expression(&mut self, parse_result: &ParseResult) -> Result<ParsedExpression> {
        self.fold_conjunction(parse_result, ExpressionType::ConjunctionOr)
    }

    /// `TransformLogicalAndExpression` and `TransformColDefAndExpr`.
    pub(super) fn transform_logical_and_expression(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<ParsedExpression> {
        self.fold_conjunction(parse_result, ExpressionType::ConjunctionAnd)
    }

    /// `ApplyNotKeywords`: `NOT NOT x`.
    fn apply_not_keywords(&mut self, count: usize, mut expr: ParsedExpression) -> Result<ParsedExpression> {
        self.stack_check(count)?;
        for _ in 0..count {
            expr = ParsedExpression::operator(ExpressionType::OperatorNot, vec![expr]);
        }
        Ok(expr)
    }

    /// `TransformNotExpression`: the number of `NOT`s of a `NotExpression <- NotKeyword+`.
    /// DuckDB transforms the keywords before the operand, and while it does, each counts
    /// as a level of the expression (a chain link): a chain of them under enclosing
    /// expressions (a lambda's body in a function's argument) is the transformer's depth
    /// error.
    fn transform_not_expression(&mut self, parse_result: &ParseResult) -> Result<usize> {
        let weight = self.expression_depth_weight(parse_result);
        self.enter_expression(weight)?;
        self.expression_depth -= weight;
        Ok(parse_result.list()?.repeat(0)?.len())
    }

    /// `TransformLogicalNotExpression`: `NOT* IsExpression`.
    pub(super) fn transform_logical_not_expression(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<ParsedExpression> {
        let list = parse_result.list()?;
        let count = match list.optional(0)? {
            Some(not) => Some(self.transform_not_expression(not)?),
            None => None,
        };
        let expr: ParsedExpression = self.transform_child(list, 1)?;
        match count {
            Some(count) => self.apply_not_keywords(count, expr),
            None => Ok(expr),
        }
    }

    /// `TransformNotComparisonOperand`: `NOT* IsExpression` after a comparison operator.
    pub(super) fn transform_not_comparison_operand(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<ParsedExpression> {
        let list = parse_result.list()?;
        let count = self.transform_not_expression(list.child(0)?)?;
        let expr: ParsedExpression = self.transform_child(list, 1)?;
        self.apply_not_keywords(count, expr)
    }

    /// `TransformIsExpression`: an operand followed by `IS` tests and the tails that may
    /// follow them.
    pub(super) fn transform_is_expression(&mut self, parse_result: &ParseResult) -> Result<ParsedExpression> {
        let list = parse_result.list()?;
        let mut expr: ParsedExpression = self.transform_child(list, 0)?;
        let Some(continuation) = list.optional(1)? else {
            return Ok(expr);
        };
        let weight = self.expression_depth_weight(continuation);
        self.enter_expression(weight)?;
        let tails = self.transform_is_expression_continuation(continuation);
        self.expression_depth -= weight;
        let mut previous = 0u8;
        for tail in tails? {
            let kind = tail.kind();
            if kind == previous && (kind == 1 || kind == 2) {
                return Err(Error::parser(
                    "Chained comparisons are not supported, use AND to combine comparisons",
                ));
            }
            expr = match tail {
                IsExpressionTail::Test(test) => apply_is_test(expr, test)?,
                IsExpressionTail::Distinct(ty, right) | IsExpressionTail::Comparison(ty, right) => {
                    build::comparison(ty, expr, right)
                }
                IsExpressionTail::Other(other) => self.apply_other_operator_tails(expr, vec![other])?,
                IsExpressionTail::Cast(cast) => apply_cast_operator(expr, cast)?,
            };
            previous = kind;
        }
        Ok(expr)
    }

    /// `TransformIsExpressionContinuation`: `IsTest IsExpressionTail*`.
    fn transform_is_expression_continuation(&mut self, parse_result: &ParseResult) -> Result<Vec<IsExpressionTail>> {
        let list = parse_result.list()?;
        let mut result = vec![IsExpressionTail::Test(self.transform_child(list, 0)?)];
        for tail in tails(list, 1)? {
            // IsExpressionTail <- IsTestTail / IsDistinctTail / IsComparisonTail / ...
            let alternative = tail.list()?.choice(0)?;
            let inner = alternative.list()?.child(0)?;
            result.push(match alternative.name {
                "IsTestTail" => IsExpressionTail::Test(self.transform(inner)?),
                "IsDistinctTail" => {
                    let (ty, right) = self.transform_comparison_tail(inner)?;
                    IsExpressionTail::Distinct(ty, right)
                }
                "IsComparisonTail" => {
                    let (ty, right) = self.transform_comparison_tail(inner)?;
                    IsExpressionTail::Comparison(ty, right)
                }
                "IsOtherOperatorTail" => IsExpressionTail::Other(self.transform_other_operator_tail(inner)?),
                "IsCastTail" => IsExpressionTail::Cast(self.transform(inner)?),
                _ => {
                    return Err(Error::internal(format!(
                        "Unexpected IsExpressionTail alternative '{}'",
                        alternative.name
                    )));
                }
            });
        }
        Ok(result)
    }

    /// `TransformIsLiteral`: `IS [NOT] TRUE/FALSE/NULL/UNKNOWN`, without its operand.
    pub(super) fn transform_is_literal(&mut self, parse_result: &ParseResult) -> Result<ParsedExpression> {
        let list = parse_result.list()?;
        let has_not = list.has(1)?;
        let value = self.is_literal_value(list.child(2)?)?;
        if value.is_null() {
            let ty = if has_not {
                ExpressionType::OperatorIsNotNull
            } else {
                ExpressionType::OperatorIsNull
            };
            return Ok(ParsedExpression::operator(ty, Vec::new()));
        }
        let ty = if has_not {
            ExpressionType::CompareDistinctFrom
        } else {
            ExpressionType::CompareNotDistinctFrom
        };
        Ok(build::comparison(
            ty,
            operand_placeholder(),
            ParsedExpression::constant(value),
        ))
    }

    /// The value of `IsLiteralValue <- TrueLiteral / FalseLiteral / NullLiteral / UnknownLiteral`.
    fn is_literal_value(&mut self, parse_result: &ParseResult) -> Result<Value> {
        let alternative = parse_result.list()?.choice(0)?;
        Ok(match alternative.name {
            "TrueLiteral" => Value::boolean(true),
            "FalseLiteral" => Value::boolean(false),
            _ => Value::default(),
        })
    }

    /// `TransformNotNull` / `TransformIsNull`: `NOT NULL`, `NOTNULL` and `ISNULL`.
    pub(super) fn transform_not_null(&mut self, _parse_result: &ParseResult) -> Result<ParsedExpression> {
        Ok(ParsedExpression::operator(ExpressionType::OperatorIsNotNull, Vec::new()))
    }

    /// `TransformIsNull`: `ISNULL`.
    pub(super) fn transform_is_null(&mut self, _parse_result: &ParseResult) -> Result<ParsedExpression> {
        Ok(ParsedExpression::operator(ExpressionType::OperatorIsNull, Vec::new()))
    }

    /// `TransformIsDistinctFromExpression`: `a IS [NOT] DISTINCT FROM b`.
    pub(super) fn transform_is_distinct_from_expression(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<ParsedExpression> {
        let list = parse_result.list()?;
        let mut expr: ParsedExpression = self.transform_child(list, 0)?;
        let tails = tails(list, 1)?;
        if tails.len() > 1 {
            return Err(Error::parser(
                "Chained comparisons are not supported, use AND to combine comparisons",
            ));
        }
        for tail in tails {
            let (ty, right) = self.transform_comparison_tail(tail)?;
            expr = build::comparison(ty, expr, right);
        }
        Ok(expr)
    }

    /// `TransformComparisonExpression`: `a op b`.
    pub(super) fn transform_comparison_expression(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<ParsedExpression> {
        let list = parse_result.list()?;
        let mut expr: ParsedExpression = self.transform_child(list, 0)?;
        let tails = tails(list, 1)?;
        if tails.len() > 1 {
            return Err(Error::parser(
                "Chained comparisons are not supported, use AND to combine comparisons",
            ));
        }
        self.stack_check(tails.len())?;
        for tail in tails {
            let (ty, right) = self.transform_comparison_tail(tail)?;
            expr = build::comparison(ty, expr, right);
        }
        Ok(expr)
    }

    /// `TransformComparisonExpressionTail` and `TransformIsDistinctFromTail`: the
    /// comparison and its right operand.
    fn transform_comparison_tail(&mut self, parse_result: &ParseResult) -> Result<(ExpressionType, ParsedExpression)> {
        let list = parse_result.list()?;
        let operator = list.child(0)?;
        let ty = if operator.name == "IsDistinctFromOp" {
            if operator.list()?.has(1)? {
                ExpressionType::CompareNotDistinctFrom
            } else {
                ExpressionType::CompareDistinctFrom
            }
        } else {
            // ComparisonOperator <- OperatorEqual / OperatorNotEqual / ...
            let alternative = operator.list()?.choice(0)?;
            match alternative.name {
                "OperatorEqual" => ExpressionType::CompareEqual,
                "OperatorNotEqual" => ExpressionType::CompareNotequal,
                "OperatorLessThan" => ExpressionType::CompareLessthan,
                "OperatorGreaterThan" => ExpressionType::CompareGreaterthan,
                "OperatorLessThanEquals" => ExpressionType::CompareLessthanorequalto,
                "OperatorGreaterThanEquals" => ExpressionType::CompareGreaterthanorequalto,
                other => {
                    return Err(Error::internal(format!("Unexpected comparison operator '{other}'")));
                }
            }
        };
        let right: ParsedExpression = self.transform_child(list, 1)?;
        Ok((ty, right))
    }

    /// `TransformBetweenInLikeExpression`: `a [NOT] IN (...)`* `[NOT] BETWEEN/LIKE ...`.
    pub(super) fn transform_between_in_like_expression(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<ParsedExpression> {
        let list = parse_result.list()?;
        let mut expr: ParsedExpression = self.transform_child(list, 0)?;
        let mut predicates = Vec::new();
        for predicate in tails(list, 1)? {
            // InPredicate <- 'NOT'? InClause CastOperator*
            let predicate_list = predicate.list()?;
            let has_not = predicate_list.has(0)?;
            let in_clause: ParsedExpression = self.transform_child(predicate_list, 1)?;
            let mut casts = Vec::new();
            for cast in tails(predicate_list, 2)? {
                casts.push(self.transform(cast)?);
            }
            predicates.push(BetweenInLikeOperator {
                has_not,
                expression: in_clause,
                casts,
            });
        }
        let between_like = match list.optional(2)? {
            Some(op) => {
                // BetweenLikeOp <- 'NOT'? BetweenLikeOpExpression
                let op_list = op.list()?;
                let has_not = op_list.has(0)?;
                let expression: ParsedExpression = self.transform_child(op_list, 1)?;
                if has_not
                    && let ParsedExpressionKind::Function(function) = &expression.kind
                    && function.function_name().clone().as_bytes().starts_with(b"!")
                {
                    return Err(Error::parser(
                        "NOT cannot precede an operator that is already negated (!~~, !~~*, !~ or !~*)",
                    ));
                }
                Some(BetweenInLikeOperator {
                    has_not,
                    expression,
                    casts: Vec::new(),
                })
            }
            None => None,
        };
        let count = predicates.iter().map(|p| 1 + p.casts.len()).sum::<usize>() + usize::from(between_like.is_some());
        if count == 0 {
            return Ok(expr);
        }
        self.stack_check(count)?;
        for mut predicate in predicates {
            let casts = std::mem::take(&mut predicate.casts);
            expr = apply_between_in_like_operator(expr, predicate);
            for cast in casts {
                expr = apply_cast_operator(expr, cast)?;
            }
        }
        if let Some(between_like) = between_like {
            expr = apply_between_in_like_operator(expr, between_like);
        }
        Ok(expr)
    }

    /// `TransformInClause`: `IN InExpression`.
    pub(super) fn transform_in_clause(&mut self, parse_result: &ParseResult) -> Result<ParsedExpression> {
        self.transform_child(parse_result.list()?, 1)
    }

    /// `TransformInContainsExpression`: `x IN list_expression` is `contains(list, x)`.
    pub(super) fn transform_in_contains_expression(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<ParsedExpression> {
        let list: ParsedExpression = self.transform_child(parse_result.list()?, 0)?;
        Ok(build::function("contains", vec![list]))
    }

    /// `TransformBetweenClause`: `BETWEEN [ASYMMETRIC] lower AND upper`, without its operand.
    pub(super) fn transform_between_clause(&mut self, parse_result: &ParseResult) -> Result<ParsedExpression> {
        let list = parse_result.list()?;
        let lower: ParsedExpression = self.transform_child(list, 2)?;
        let upper: ParsedExpression = self.transform_child(list, 4)?;
        Ok(ParsedExpression::new(
            ExpressionType::CompareBetween,
            ParsedExpressionKind::Between(BetweenExpression {
                input: Box::new(operand_placeholder()),
                lower: Box::new(lower),
                upper: Box::new(upper),
            }),
        ))
    }

    /// The function a `LikeVariations` alternative stands for.
    fn like_variation(&self, parse_result: &ParseResult) -> Result<String> {
        let regex = self.regex_match_operator_function_name();
        let alternative = parse_result.list()?.choice(0)?;
        Ok(match alternative.name {
            "LikeToken" => "~~".to_owned(),
            "ILikeToken" => "~~*".to_owned(),
            "GlobToken" => "~~~".to_owned(),
            "SimilarToToken" => "regexp_full_match".to_owned(),
            "RegexMatchToken" => regex.to_owned(),
            "RegexInsensitiveMatchToken" => format!("{regex}__case_insensitive"),
            "NotILikeOp" => "!~~*".to_owned(),
            "NotLikeOp" => "!~~".to_owned(),
            "NotRegexInsensitiveMatchOp" => format!("!{regex}__case_insensitive"),
            "NotSimilarToOp" => format!("!{regex}"),
            other => return Err(Error::internal(format!("Unexpected like variation '{other}'"))),
        })
    }

    /// `RegexMatchOperatorFunctionName`: `~` matches partially unless
    /// `regex_match_operator_semantics` is `full`.
    fn regex_match_operator_function_name(&self) -> &'static str {
        if self.options.regex_full_match {
            "regexp_full_match"
        } else {
            "regexp_matches"
        }
    }

    /// `TransformLikeClause`: `LIKE/ILIKE/GLOB/SIMILAR TO/~ pattern [ESCAPE escape]`, without
    /// its operand.
    pub(super) fn transform_like_clause(&mut self, parse_result: &ParseResult) -> Result<ParsedExpression> {
        let list = parse_result.list()?;
        let mut like_variation = self.like_variation(list.child(0)?)?;
        let case_insensitive_regex = try_remove_regex_case_insensitive_suffix(&mut like_variation);
        let is_regex_operator = is_regex_match_function_name(&like_variation);
        let mut children: Vec<ParsedExpression> = vec![self.transform_child(list, 1)?];
        let escape = list.optional(2)?;
        if case_insensitive_regex && escape.is_some() {
            return Err(Error::parser(
                "ESCAPE clause is not supported with case-insensitive regular expression match operators",
            ));
        }
        if is_regex_operator && escape.is_some() {
            return Err(Error::parser(
                "ESCAPE clause is not supported with SIMILAR TO and regular expression match operators",
            ));
        }
        if let Some(escape) = escape {
            match like_variation.as_str() {
                "~~" => "like_escape".clone_into(&mut like_variation),
                "~~*" => "ilike_escape".clone_into(&mut like_variation),
                _ => {}
            }
            // EscapeClause <- 'ESCAPE' OtherOperatorExpression
            children.push(self.transform_child(escape.list()?, 1)?);
        }
        if case_insensitive_regex {
            children.push(build::varchar_constant("i"));
        }
        if is_regex_operator {
            Ok(build::function(&like_variation, children))
        } else {
            Ok(operator_function(&like_variation, children))
        }
    }

    /// `TransformInfixOtherOperatorExpression`: `a op b`, `a op ANY (b)` and `a -> b`.
    pub(super) fn transform_infix_other_operator_expression(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<ParsedExpression> {
        let list = parse_result.list()?;
        let expr: ParsedExpression = self.transform_child(list, 0)?;
        let mut other_tails = Vec::new();
        for tail in tails(list, 1)? {
            other_tails.push(self.transform_other_operator_tail(tail)?);
        }
        self.apply_other_operator_tails(expr, other_tails)
    }

    /// The rest of `TransformInfixOtherOperatorExpression`: applies the tails in turn.
    fn apply_other_operator_tails(
        &mut self,
        mut expr: ParsedExpression,
        tails: Vec<OtherOperatorTail>,
    ) -> Result<ParsedExpression> {
        for tail in tails {
            let right = tail.expression;
            if tail.is_arrow {
                expr = lambda_expression(expr, right, LambdaSyntaxType::SingleArrow);
                for link in tail.arrow_chain {
                    expr = if link.is_double_arrow {
                        transform_operator_function("->>", vec![expr, link.expression])?
                    } else {
                        lambda_expression(expr, link.expression, LambdaSyntaxType::SingleArrow)
                    };
                }
                continue;
            }
            if !tail.op.is_any_all {
                expr = transform_operator_function(&tail.op.name, vec![expr, right])?;
                continue;
            }
            let is_any = tail.op.is_any;
            let expression_type = crate::operator_to_expression_type(&tail.op.name);
            if tail.is_subquery {
                if expression_type == ExpressionType::Invalid {
                    return Err(Error::parser(
                        "ANY and ALL operators require one of =,<>,>,<,>=,<= comparisons!",
                    ));
                }
                let ParsedExpressionKind::Subquery(subquery) = right.kind else {
                    return Err(Error::internal("ANY/ALL subquery tail without a subquery"));
                };
                let comparison = if is_any {
                    expression_type
                } else {
                    crate::negate_comparison(expression_type)?
                };
                let result = subquery_expression(SubqueryType::Any, *subquery.subquery, Some(expr), comparison);
                if !is_any {
                    // [= ALL()] is [NOT(<> ANY())]
                    return Ok(ParsedExpression::operator(ExpressionType::OperatorNot, vec![result]));
                }
                expr = result;
                continue;
            }
            if let Some((function_name, negated, case_insensitive)) = self.regex_match_operator(&tail.op.name) {
                expr = transform_regex_any_all_list(expr, right, function_name, negated, case_insensitive, is_any);
                continue;
            }
            // left = ANY(right) is left = ANY((SELECT UNNEST(right)))
            if expression_type == ExpressionType::Invalid {
                return Err(Error::parser(format!(
                    "Unsupported comparison \"{}\" for ANY/ALL subquery",
                    tail.op.name
                )));
            }
            let mut select_node = build::select_node();
            select_node.select_list.push(build::function("UNNEST", vec![right]));
            select_node.from_table = Box::new(build::empty_table_ref());
            let select = build::select_statement(build::query_node(QueryNodeKind::Select(Box::new(select_node))));
            let comparison = if is_any {
                expression_type
            } else {
                crate::negate_comparison(expression_type)?
            };
            let result = subquery_expression(SubqueryType::Any, select, Some(expr), comparison);
            if !is_any {
                return Ok(ParsedExpression::operator(ExpressionType::OperatorNot, vec![result]));
            }
            return Ok(result);
        }
        Ok(expr)
    }

    /// `TryGetRegexMatchOperator`: the function, negation and case sensitivity of `~`,
    /// `!~`, `~*` and `!~*`.
    fn regex_match_operator(&self, op: &str) -> Option<(&'static str, bool, bool)> {
        let name = self.regex_match_operator_function_name();
        match op {
            "~" => Some((name, false, false)),
            "!~" => Some((name, true, false)),
            "~*" => Some((name, false, true)),
            "!~*" => Some((name, true, true)),
            _ => None,
        }
    }

    /// A tail of the `OtherOperatorExpression` level:
    /// `OtherOperatorTail <- AnyAllSubqueryTail / OtherOperatorExpressionTail / SingleArrowTail`.
    fn transform_other_operator_tail(&mut self, parse_result: &ParseResult) -> Result<OtherOperatorTail> {
        let alternative = match parse_result.name {
            "OtherOperatorTail" => parse_result.list()?.choice(0)?,
            _ => parse_result,
        };
        let list = alternative.list()?;
        match alternative.name {
            "AnyAllSubqueryTail" => {
                let op = self.transform_parsed_operator(list.child(0)?)?;
                // SubqueryReference <- Parens(SelectStatementInternal)
                let subquery: SelectStatement = self.transform(list.child(1)?.list()?.child(0)?.parens_content()?)?;
                let expression = subquery_expression(SubqueryType::Scalar, subquery, None, ExpressionType::Invalid);
                Ok(OtherOperatorTail {
                    op,
                    expression,
                    is_subquery: true,
                    is_arrow: false,
                    arrow_chain: Vec::new(),
                })
            }
            "OtherOperatorExpressionTail" => {
                let op = self.transform_parsed_operator(list.child(0)?)?;
                let expression: ParsedExpression = self.transform_child(list, 1)?;
                Ok(OtherOperatorTail {
                    op,
                    expression,
                    is_subquery: false,
                    is_arrow: false,
                    arrow_chain: Vec::new(),
                })
            }
            "SingleArrowTail" => {
                let (expression, arrow_chain) = self.transform_single_arrow_body(list.child(1)?)?;
                Ok(OtherOperatorTail {
                    op: ParsedOperator {
                        name: "->".to_owned(),
                        ..ParsedOperator::default()
                    },
                    expression,
                    is_subquery: false,
                    is_arrow: true,
                    arrow_chain,
                })
            }
            "DoubleArrowTail" => {
                let expression: ParsedExpression = self.transform_child(list, 1)?;
                Ok(OtherOperatorTail {
                    op: ParsedOperator {
                        name: "->>".to_owned(),
                        ..ParsedOperator::default()
                    },
                    expression,
                    is_subquery: false,
                    is_arrow: false,
                    arrow_chain: Vec::new(),
                })
            }
            other => Err(Error::internal(format!("Unexpected other operator tail '{other}'"))),
        }
    }

    /// `SingleArrowBody <- ArrowChainBody / ArrowFullBody`: the operand of a `->` and the
    /// arrows that chain after it (`TransformArrowChainBody`, `TransformArrowFullBody`).
    fn transform_single_arrow_body(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<(ParsedExpression, Vec<ArrowChainLink>)> {
        let alternative = parse_result.list()?.choice(0)?;
        let list = alternative.list()?;
        if alternative.name == "ArrowFullBody" {
            return Ok((self.transform_child(list, 0)?, Vec::new()));
        }
        let weight = self.expression_depth_weight(alternative);
        self.enter_expression(weight)?;
        let result = (|| {
            let expression: ParsedExpression = self.transform_child(list, 0)?;
            let mut chain = Vec::new();
            for tail in list.repeat(1)? {
                // ArrowChainTail <- DoubleArrowTail / SingleArrowTail
                let inner = tail.list()?.choice(0)?;
                let other = self.transform_other_operator_tail(inner)?;
                chain.push(ArrowChainLink {
                    is_double_arrow: !other.is_arrow,
                    expression: other.expression,
                });
                chain.extend(other.arrow_chain);
            }
            Ok((expression, chain))
        })();
        self.expression_depth -= weight;
        result
    }

    /// `OtherOperator <- AnyAllParsedOperator / NamedOtherOperator`, and the
    /// `AnyAllParsedOperator` of `AnyAllSubqueryTail`.
    fn transform_parsed_operator(&mut self, parse_result: &ParseResult) -> Result<ParsedOperator> {
        let alternative = match parse_result.name {
            "OtherOperator" => parse_result.list()?.choice(0)?,
            _ => parse_result,
        };
        let list = alternative.list()?;
        match alternative.name {
            "AnyAllParsedOperator" => {
                // AnyAllOperator <- AnyOperatorLiteral AnyOrAll
                let any_all = list.list(0)?;
                let name = any_all.child(0)?.identifier().or_else(|_| any_all.child(0)?.operator())?;
                let is_any = any_all.list(1)?.choice(0)?.name == "SubqueryAny";
                Ok(ParsedOperator {
                    name: name.to_owned(),
                    is_any_all: true,
                    is_any,
                })
            }
            "NamedOtherOperator" => {
                let child = list.choice(0)?;
                let name = match child.name {
                    "QualifiedOperator" => self.transform_qualified_operator(child)?,
                    _ => child.operator().or_else(|_| child.identifier())?.to_owned(),
                };
                Ok(ParsedOperator {
                    name,
                    ..ParsedOperator::default()
                })
            }
            other => Err(Error::internal(format!("Unexpected other operator '{other}'"))),
        }
    }

    /// `TransformQualifiedOperator`: `OPERATOR(schema.op)`.
    pub(super) fn transform_qualified_operator(&mut self, parse_result: &ParseResult) -> Result<String> {
        // QualifiedOperatorContents <- ColIdDot* AnyOperatorLiteral
        let contents = parse_result.list()?.child(1)?.parens_content()?.list()?;
        let mut parts: Vec<String> = Vec::new();
        if let Some(dots) = contents.optional(0)? {
            for dot in dots.repeat()? {
                parts.push(self.transform_child(dot.list()?, 0)?);
            }
        }
        let operator = contents.child(1)?;
        parts.push(operator.operator().or_else(|_| operator.identifier())?.to_owned());
        Ok(parts.join("."))
    }

    /// `TransformBitwiseExpression`: `a & b`, `a | b`, `a << b`, `a >> b`.
    pub(super) fn transform_bitwise_expression(&mut self, parse_result: &ParseResult) -> Result<ParsedExpression> {
        self.transform_binary_level(parse_result, |_, op| op)
    }

    /// `TransformAdditiveExpression`: `a + b`, `a - b`; the operator is located at its token.
    pub(super) fn transform_additive_expression(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<ParsedExpression> {
        let list = parse_result.list()?;
        let mut expr: ParsedExpression = self.transform_child(list, 0)?;
        let tails = tails(list, 1)?;
        self.stack_check(tails.len())?;
        for tail in tails {
            let tail_list = tail.list()?;
            let term = tail_list.child(0)?;
            let op = choice_keyword(term)?;
            let right: ParsedExpression = self.transform_child(tail_list, 1)?;
            let mut function = operator_function(&op, vec![expr, right]);
            function.query_location = term.offset.map(|offset| offset as u64);
            expr = function;
        }
        Ok(expr)
    }

    /// `TransformMultiplicativeExpression`: `a * b`, `a / b` (`//` under
    /// `integer_division`), `a // b`, `a % b`.
    pub(super) fn transform_multiplicative_expression(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<ParsedExpression> {
        let integer_division = self.options.integer_division;
        self.transform_binary_level(parse_result, move |_, op| {
            if op == "/" && integer_division { "//".to_owned() } else { op }
        })
    }

    /// `TransformExponentiationExpression`: `a ^ b`, `a ** b`.
    pub(super) fn transform_exponentiation_expression(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<ParsedExpression> {
        self.transform_binary_level(parse_result, |_, op| op)
    }

    /// A left-associative level of `Operand (Operator Operand)*` whose operators are
    /// keyword choices and become operator functions.
    fn transform_binary_level(
        &mut self,
        parse_result: &ParseResult,
        map_operator: impl Fn(&Self, String) -> String,
    ) -> Result<ParsedExpression> {
        let list = parse_result.list()?;
        let mut expr: ParsedExpression = self.transform_child(list, 0)?;
        let tails = tails(list, 1)?;
        self.stack_check(tails.len())?;
        for tail in tails {
            let tail_list = tail.list()?;
            let op = map_operator(self, choice_keyword(tail_list.child(0)?)?);
            let right: ParsedExpression = self.transform_child(tail_list, 1)?;
            expr = operator_function(&op, vec![expr, right]);
        }
        Ok(expr)
    }

    /// `TransformTildeExpression`: `~ x`.
    pub(super) fn transform_tilde_expression(&mut self, parse_result: &ParseResult) -> Result<ParsedExpression> {
        let list = parse_result.list()?;
        let mut expr: ParsedExpression = self.transform_child(list, 1)?;
        let prefixes = tails(list, 0)?;
        self.stack_check(prefixes.len())?;
        for _ in prefixes {
            expr = transform_operator_function("~", vec![expr])?;
        }
        Ok(expr)
    }

    /// `TransformCollateExpression`: `x COLLATE name`.
    pub(super) fn transform_collate_expression(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<ParsedExpression> {
        let list = parse_result.list()?;
        let mut expr: ParsedExpression = self.transform_child(list, 0)?;
        for tail in tails(list, 1)? {
            let collation: ParsedExpression = self.transform_child(tail.list()?, 1)?;
            let collation = match &collation.kind {
                ParsedExpressionKind::Constant(constant) => constant.value()?.to_varchar()?,
                ParsedExpressionKind::ColumnRef(column) => column
                    .column_names
                    .iter()
                    .map(|name| String::from_utf8_lossy(name.as_bytes()).into_owned())
                    .collect::<Vec<_>>()
                    .join("."),
                _ => {
                    return Err(Error::not_implemented(format!(
                        "Unexpected expression encountered for collate, {:?}",
                        collation.expression_class()
                    )));
                }
            };
            expr = ParsedExpression::new(
                ExpressionType::Collate,
                ParsedExpressionKind::Collate(CollateExpression {
                    child: Box::new(expr),
                    collation: collation.into(),
                }),
            );
        }
        Ok(expr)
    }

    /// `TransformAtTimeZoneExpression`: `x AT TIME ZONE tz` is `timezone(tz, x)`.
    pub(super) fn transform_at_time_zone_expression(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<ParsedExpression> {
        let list = parse_result.list()?;
        let mut expr: ParsedExpression = self.transform_child(list, 0)?;
        for tail in tails(list, 1)? {
            let time_zone: ParsedExpression = self.transform_child(tail.list()?, 1)?;
            expr = build::function("timezone", vec![time_zone, expr]);
        }
        Ok(expr)
    }

    /// `TransformCustomPrefixExpression`: `op x` for a user-defined prefix operator.
    pub(super) fn transform_custom_prefix_expression(
        &mut self,
        parse_result: &ParseResult,
    ) -> Result<ParsedExpression> {
        let list = parse_result.list()?;
        let operator = list.child(0)?;
        let name = operator.identifier().or_else(|_| operator.operator())?.to_owned();
        let operand: ParsedExpression = self.transform_child(list, 1)?;
        transform_operator_function(&name, vec![operand])
    }

    /// `FinalizePrefixExpressionTrampoline`: `- x` and `+ x`; a minus sign folds into the
    /// number literal it precedes, so `-9223372036854775808` stays exact.
    pub(super) fn transform_prefix_expression(&mut self, parse_result: &ParseResult) -> Result<ParsedExpression> {
        let list = parse_result.list()?;
        let operand = list.child(1)?;
        let mut expr: ParsedExpression = self.transform(operand)?;
        let mut literal = numeric_literal_text(operand);
        let mut prefixes = Vec::new();
        for prefix in tails(list, 0)? {
            // PrefixOperator <- QualifiedOperator / MinusPrefixOperator / PlusPrefixOperator
            let alternative = prefix.list()?.choice(0)?;
            prefixes.push(match alternative.name {
                "QualifiedOperator" => self.transform_qualified_operator(alternative)?,
                "MinusPrefixOperator" => "-".to_owned(),
                _ => "+".to_owned(),
            });
        }
        for prefix in prefixes.iter().rev() {
            if prefix == "-"
                && let Some(text) = &literal
            {
                // a new constant: it gets the location of the prefix expression
                let negated = negate_number_text(text);
                expr = super::common::number_literal_expression(&negated)?;
                expr.query_location = None;
                literal = Some(negated);
                continue;
            }
            literal = None;
            let mut function = build::function(prefix, vec![expr]);
            if let ParsedExpressionKind::Function(inner) = &mut function.kind {
                inner.is_operator = true;
            }
            expr = function;
        }
        Ok(expr)
    }

    /// `TransformBaseExpression`: `SingleExpression Indirection*`; casts, subscripts,
    /// method calls and field accesses apply to the expression in turn.
    pub(super) fn transform_base_expression(&mut self, parse_result: &ParseResult) -> Result<ParsedExpression> {
        let list = parse_result.list()?;
        let mut expr: ParsedExpression = self.transform_child(list, 0)?;
        let Some(indirections) = list.optional(1)? else {
            return Ok(expr);
        };
        // IndirectionList <- Indirection+
        let weight = self.expression_depth_weight(indirections);
        self.enter_expression(weight)?;
        let result = self.apply_indirections(expr, indirections);
        self.expression_depth -= weight;
        expr = result?;
        Ok(expr)
    }

    fn apply_indirections(&mut self, mut expr: ParsedExpression, indirections: &ParseResult) -> Result<ParsedExpression> {
        let mut prev_indirection_was_cast = false;
        for child in indirections.list()?.repeat(0)? {
            let mut indirection: ParsedExpression = self.transform(child)?;
            match &mut indirection.kind {
                ParsedExpressionKind::Cast(cast) => {
                    *cast.child = expr;
                    prev_indirection_was_cast = true;
                }
                ParsedExpressionKind::Operator(operator) => {
                    if prev_indirection_was_cast {
                        return Err(Error::parser(
                            "Subscript/slice cannot be applied directly after a cast operator (e.g. x::TYPE[1:3] \
                             is not allowed). Wrap the cast in parentheses: (x::TYPE)[1:3]",
                        ));
                    }
                    operator.children.insert(0, expr);
                    prev_indirection_was_cast = false;
                }
                ParsedExpressionKind::Function(function) => {
                    function.arguments.insert(0, FunctionArgument::from_child(expr));
                    // a method-chained call names a function too, so it takes the same rewrites
                    let lowercase_name =
                        String::from_utf8_lossy(function.function_name().as_bytes()).to_lowercase();
                    let distinct = function.distinct;
                    let has_order_by = !function.order_bys.orders.is_empty();
                    let mut children: Vec<ParsedExpression> = std::mem::take(&mut function.arguments)
                        .into_iter()
                        .map(|argument| *argument.expression)
                        .collect();
                    if let Some(rewritten) =
                        super::expression::parser_function_rewrite(&lowercase_name, &mut children, true)?
                    {
                        let upper_name = lowercase_name.to_uppercase();
                        if distinct {
                            return Err(Error::parser(format!(
                                "DISTINCT is not supported in {upper_name} expressions"
                            )));
                        }
                        if has_order_by {
                            return Err(Error::parser(format!(
                                "ORDER BY is not supported in {upper_name} expressions"
                            )));
                        }
                        indirection = rewritten;
                    } else {
                        function.arguments = children.into_iter().map(FunctionArgument::from_child).collect();
                    }
                    prev_indirection_was_cast = false;
                }
                ParsedExpressionKind::Constant(_) => {
                    indirection = ParsedExpression::operator(ExpressionType::StructExtract, vec![expr, indirection]);
                    prev_indirection_was_cast = false;
                }
                _ => {
                    return Err(Error::not_implemented(
                        "Unhandled case for Base Expression with indirection",
                    ));
                }
            }
            expr = indirection;
        }
        Ok(expr)
    }
}

/// The text of the number literal `parse_result` stands for, if it is one (possibly in
/// parentheses or under minus signs): the transformed expression is then a numeric
/// literal constant, which a further minus sign folds into (`Literal::Negate`).
fn numeric_literal_text(parse_result: &ParseResult) -> Option<String> {
    match parse_result.name {
        "NumberLiteral" => parse_result.number().ok().map(str::to_owned),
        "LiteralExpression" => {
            let alternative = parse_result.list().ok()?.choice(0).ok()?;
            numeric_literal_text(alternative)
        }
        "ParensExpression" => {
            let inner = parse_result.list().ok()?.child(0).ok()?.parens_content().ok()?;
            numeric_literal_text(inner)
        }
        "PrefixExpression" => {
            let list = parse_result.list().ok()?;
            let mut text = numeric_literal_text(list.child(1).ok()?)?;
            let prefixes = tails(list, 0).ok()?;
            for prefix in prefixes.iter().rev() {
                let alternative = prefix.list().ok()?.choice(0).ok()?;
                if alternative.name != "MinusPrefixOperator" {
                    return None;
                }
                text = negate_number_text(&text);
            }
            Some(text)
        }
        name if super::passthrough::is_passthrough_rule(name) => {
            numeric_literal_text(super::passthrough_child(parse_result).ok()?)
        }
        _ => None,
    }
}

/// `Literal::Negate`: toggles the leading minus sign of a number's text.
fn negate_number_text(text: &str) -> String {
    match text.strip_prefix('-') {
        Some(positive) => positive.to_owned(),
        None => format!("-{text}"),
    }
}
