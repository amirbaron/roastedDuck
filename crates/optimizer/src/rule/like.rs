//! `LIKE` and `GLOB` patterns as cheaper string functions (DuckDB's `LikeOptimizationRule`) and
//! `prefix`/`contains`/`suffix` with an empty needle (DuckDB's `EmptyNeedleRemovalRule`).

use roastedduck_ast::ExpressionType;
use roastedduck_common::Result;
use roastedduck_planner::{Expression, ExpressionKind};
use roastedduck_types::{LogicalType, LogicalTypeId, PhysicalType, Value};

use super::RuleOutcome;
use crate::expression_rewriter::RuleContext;
use crate::expression_util::{constant_or_null, try_evaluate_scalar};
use crate::optimizer::bind_scalar_function;

/// How a pattern is matched (`PatternMatchType`).
#[derive(Clone, Copy)]
enum PatternMatch {
    Like,
    Glob,
}

impl PatternMatch {
    /// The wildcard for any number of characters.
    const fn any(self) -> u8 {
        match self {
            Self::Like => b'%',
            Self::Glob => b'*',
        }
    }

    /// A pattern without wildcards (`PatternIsConstant`).
    fn is_constant(self, pattern: &[u8]) -> bool {
        let special: &[u8] = match self {
            Self::Like => b"%_",
            Self::Glob => b"*?[\\",
        };
        !pattern.iter().any(|c| special.contains(c))
    }

    /// Where the pattern starts and ends without the leading and the trailing [`Self::any`]s.
    fn trimmed(self, pattern: &[u8]) -> (usize, usize) {
        let start = pattern
            .iter()
            .position(|&c| c != self.any())
            .unwrap_or(pattern.len());
        let end = pattern
            .iter()
            .rposition(|&c| c != self.any())
            .map_or(0, |i| i + 1);
        (start, end)
    }

    /// The function that tests for the pattern's only text: `abc%` is a prefix, `%abc` a
    /// suffix and `%abc%` contained (`PatternIsPrefix`, `PatternIsSuffix`,
    /// `PatternIsContains`).
    fn function(self, pattern: &[u8]) -> Option<&'static str> {
        let (start, end) = self.trimmed(pattern);
        if end != pattern.len() && self.is_constant(&pattern[..end]) {
            Some("prefix")
        } else if start != 0 && self.is_constant(&pattern[start..]) {
            Some("suffix")
        } else if start != 0 && end != pattern.len() && self.is_constant(&pattern[start..end]) {
            Some("contains")
        } else {
            None
        }
    }
}

pub fn like_optimization(
    context: &RuleContext<'_>,
    expression: &mut Expression,
    _: bool,
) -> Result<RuleOutcome> {
    let return_type = expression.return_type.clone();
    let ExpressionKind::Function(function) = &mut expression.kind else {
        return Ok(RuleOutcome::Unchanged);
    };
    let (matching, is_not_like) = match &*function.function.name {
        b"~~" => (PatternMatch::Like, false),
        b"!~~" => (PatternMatch::Like, true),
        b"~~~" => (PatternMatch::Glob, false),
        b"!~~~" => (PatternMatch::Glob, true),
        _ => return Ok(RuleOutcome::Unchanged),
    };
    if function.children.len() != 2 {
        return Ok(RuleOutcome::Unchanged);
    }
    let Some(constant) = function.children[1].as_constant() else {
        return Ok(RuleOutcome::Unchanged);
    };
    if constant.is_null() {
        return Ok(RuleOutcome::Replaced(Expression::constant(Value::null(
            return_type,
        ))));
    }
    let Some(value) = try_evaluate_scalar(context.client, &function.children[1]) else {
        return Ok(RuleOutcome::Unchanged);
    };
    let Some(pattern) = value.as_bytes().map(<[u8]>::to_vec) else {
        return Ok(RuleOutcome::Unchanged);
    };
    let mut children = std::mem::take(&mut function.children);
    if matching.is_constant(&pattern) {
        let comparison = if is_not_like {
            ExpressionType::CompareNotequal
        } else {
            ExpressionType::CompareEqual
        };
        let right = children.pop();
        let left = children.pop();
        return Ok(match (left, right) {
            (Some(left), Some(right)) => {
                RuleOutcome::Replaced(Expression::comparison(comparison, left, right))
            }
            _ => RuleOutcome::Unchanged,
        });
    }
    let Some(name) = matching.function(&pattern) else {
        function.children = children;
        return Ok(RuleOutcome::Unchanged);
    };
    // The pattern without its wildcards.
    let needle: Vec<u8> = pattern.into_iter().filter(|&c| c != matching.any()).collect();
    children[1] = Expression::constant(Value::varchar(String::from_utf8_lossy(&needle)));
    let mut result = bind_scalar_function(context.client, name, children, false)?;
    if let ExpressionKind::Function(function) = &mut result.kind {
        // DuckDB uses the function objects (`PrefixFun::GetFunction()`, ...) directly.
        function.function.clear_catalog_entry();
    }
    result.return_type = return_type;
    if is_not_like {
        result = Expression::operator(ExpressionType::OperatorNot, LogicalType::BOOLEAN, vec![result]);
    }
    Ok(RuleOutcome::Replaced(result))
}

pub fn empty_needle_removal(
    context: &RuleContext<'_>,
    expression: &mut Expression,
    _: bool,
) -> Result<RuleOutcome> {
    let ExpressionKind::Function(function) = &mut expression.kind else {
        return Ok(RuleOutcome::Unchanged);
    };
    if function.children.len() != 2 {
        return Ok(RuleOutcome::Unchanged);
    }
    if &*function.function.name == b"||" && expression.return_type.id() == LogicalTypeId::Varchar {
        // A failed cast in a branch that never runs must stay unevaluated.
        for index in 0..2 {
            let child = &function.children[index];
            if child.is_foldable()
                && let Some(value) = try_evaluate_scalar(context.client, child)
                && value.logical_type().id() == LogicalTypeId::Varchar
                && value.as_bytes() == Some(&[][..])
            {
                let mut result = function.children.swap_remove(1 - index);
                result.return_type = expression.return_type.clone();
                return Ok(RuleOutcome::Replaced(result));
            }
        }
        return Ok(RuleOutcome::Unchanged);
    }
    // contains(list, '') tests for an actual element, even for a constant needle.
    if !matches!(&*function.function.name, b"prefix" | b"contains" | b"suffix")
        || function.children[0].return_type.physical_type() != PhysicalType::Varchar
    {
        return Ok(RuleOutcome::Unchanged);
    }
    let needle = &function.children[1];
    if !needle.is_foldable() {
        return Ok(RuleOutcome::Unchanged);
    }
    let Some(value) = try_evaluate_scalar(context.client, needle) else {
        return Ok(RuleOutcome::Unchanged);
    };
    if value.is_null() {
        return Ok(RuleOutcome::Replaced(Expression::constant(Value::null(
            LogicalType::BOOLEAN,
        ))));
    }
    if value.logical_type().physical_type() != PhysicalType::Varchar {
        return Ok(RuleOutcome::Unchanged);
    }
    if value.as_bytes().is_some_and(<[u8]>::is_empty) {
        let haystack = function.children.swap_remove(0);
        return Ok(RuleOutcome::Replaced(constant_or_null(
            context.client,
            vec![haystack],
            Value::boolean(true),
        )?));
    }
    Ok(RuleOutcome::Unchanged)
}

/// `NoopReplaceRemovalRule`: replace(s, x, x) is s for identical, non-null
/// constant strings. Compare bytes even if the expressions have a collation.
pub fn noop_replace_removal(
    context: &RuleContext<'_>,
    expression: &mut Expression,
    _: bool,
) -> Result<RuleOutcome> {
    let ExpressionKind::Function(function) = &mut expression.kind else {
        return Ok(RuleOutcome::Unchanged);
    };
    if &*function.function.name != b"replace" {
        return Ok(RuleOutcome::Unchanged);
    }
    let [_, needle, replacement] = function.children.as_slice() else {
        return Ok(RuleOutcome::Unchanged);
    };
    if !needle.is_foldable() || !replacement.is_foldable() {
        return Ok(RuleOutcome::Unchanged);
    }
    let (Some(needle), Some(replacement)) = (
        try_evaluate_scalar(context.client, needle),
        try_evaluate_scalar(context.client, replacement),
    ) else {
        return Ok(RuleOutcome::Unchanged);
    };
    if needle.logical_type().id() != LogicalTypeId::Varchar
        || replacement.logical_type().id() != LogicalTypeId::Varchar
        || needle.as_bytes().is_none()
        || needle.as_bytes() != replacement.as_bytes()
    {
        return Ok(RuleOutcome::Unchanged);
    }
    let mut result = function.children.swap_remove(0);
    result.return_type = expression.return_type.clone();
    Ok(RuleOutcome::Replaced(result))
}
