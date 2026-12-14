//! Copying the roots of the parse tree level by level, on a stack that holds each level.
//!
//! An expression, a query node and a table reference nest as deep as the SQL they come
//! from, and a stored view, macro, default, generated column or CHECK keeps that depth
//! (up to `max_expression_depth`, and a UNION view as many levels as it has operands).
//! A derived `Clone` copies them by recursion, which is the deepest part of reading,
//! committing, checkpointing, exporting and binding such an entry: a level of it takes
//! more stack than dropping or rendering one. These three types therefore copy each level
//! under [`roastedduck_common::stack::grow`], which continues on a new segment of the
//! thread's stack when it runs low and costs a comparison otherwise. Their subclass enums
//! keep the derived `Clone`, which reaches the next level through these impls.

use crate::{ParsedExpression, QueryNode, TableRef};

impl Clone for ParsedExpression {
    fn clone(&self) -> Self {
        roastedduck_common::stack::grow(|| Self {
            expression_type: self.expression_type,
            alias: self.alias.clone(),
            query_location: self.query_location,
            query_location_length: self.query_location_length,
            kind: self.kind.clone(),
        })
    }
}

impl Clone for QueryNode {
    fn clone(&self) -> Self {
        roastedduck_common::stack::grow(|| Self {
            modifiers: self.modifiers.clone(),
            cte_map: self.cte_map.clone(),
            kind: self.kind.clone(),
        })
    }
}

impl Clone for TableRef {
    fn clone(&self) -> Self {
        roastedduck_common::stack::grow(|| Self {
            alias: self.alias.clone(),
            sample: self.sample.clone(),
            query_location: self.query_location,
            query_location_length: self.query_location_length,
            external_dependency: self.external_dependency.clone(),
            kind: self.kind.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::{ParsedExpression, ParsedExpressionKind};

    /// 20,000 nested operators copied on a 256 KiB thread: each level grows the stack.
    #[test]
    fn deep_expressions_copy_on_a_small_stack() {
        let copied = std::thread::Builder::new()
            .stack_size(256 * 1024)
            .spawn(|| {
                let mut expression = ParsedExpression::star();
                for _ in 0..20_000 {
                    expression = ParsedExpression::operator(
                        crate::ExpressionType::OperatorNot,
                        vec![expression],
                    );
                }
                let copy = expression.clone();
                let mut depth = 0;
                let mut node = &copy;
                while let ParsedExpressionKind::Operator(operator) = &node.kind {
                    depth += 1;
                    node = &operator.children[0];
                }
                // Dropping recurses; leak both to keep the test about copying.
                std::mem::forget(expression);
                std::mem::forget(copy);
                depth
            })
            .unwrap()
            .join()
            .unwrap();
        assert_eq!(copied, 20_000);
    }
}
