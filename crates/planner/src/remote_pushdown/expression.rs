//! The expressions of a statement that may go to a server.
//!
//! What does not depend on a row is computed here (constant folding): the functions, settings
//! and macros it uses are those of the client, which the server may not have.

use roastedduck_ast::visit::{VisitorMut, walk_expression};
use roastedduck_ast::{
    FunctionExpression, ParsedExpression, ParsedExpressionKind, QualifiedName, QueryNode, TableRef,
};
use roastedduck_catalog::backend::RemotePart;
use roastedduck_catalog::{CatalogType, EntryKind};
use roastedduck_common::Result;
use roastedduck_function::Stability;

use super::{Names, Optimizer, Reference, pushdown};
use crate::binder::Binder;
use crate::expression_binder::{ConstantBinder, ExpressionBinder};

/// What of an expression can be replaced by its value.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Folding {
    All,
    /// Not the expression itself: a number in an `ORDER BY`, `GROUP BY` or `DISTINCT ON`
    /// would be the position of a column.
    Children,
}

enum Rewritten {
    /// The expression can be folded, together with the one it is part of if that can be, too.
    Foldable,
    Done(Reference),
}

enum Folded {
    Value(ParsedExpression),
    /// It depends on something else after all.
    No,
    /// Computing it fails.
    Fails,
}

impl Optimizer<'_> {
    pub(super) fn expression(
        &self,
        names: &Names<'_>,
        expression: &mut ParsedExpression,
    ) -> Result<Reference> {
        self.expression_in(names, expression, Folding::All)
    }

    pub(super) fn expressions(
        &self,
        names: &Names<'_>,
        expressions: &mut [ParsedExpression],
    ) -> Result<Reference> {
        let mut reference = Reference::NOTHING;
        for expression in expressions {
            reference = reference.merge(self.expression(names, expression)?);
        }
        Ok(reference)
    }

    /// Expressions that can be the positions of columns.
    pub(super) fn positional(
        &self,
        names: &Names<'_>,
        expressions: &mut [ParsedExpression],
    ) -> Result<Reference> {
        let mut reference = Reference::NOTHING;
        for expression in expressions {
            reference = reference.merge(self.expression_in(names, expression, Folding::Children)?);
        }
        Ok(reference)
    }

    pub(super) fn optional(
        &self,
        names: &Names<'_>,
        expression: &mut Option<Box<ParsedExpression>>,
    ) -> Result<Reference> {
        match expression {
            Some(expression) => self.expression(names, expression),
            None => Ok(Reference::NOTHING),
        }
    }

    pub(super) fn expression_in(
        &self,
        names: &Names<'_>,
        expression: &mut ParsedExpression,
        folding: Folding,
    ) -> Result<Reference> {
        match self.rewrite_expression(names, expression, folding)? {
            Rewritten::Foldable => self.fold(names, expression),
            Rewritten::Done(reference) => Ok(reference),
        }
    }

    /// Rewrites the parts of an expression. One that can be folded waits for the largest
    /// expression around it that can be, so that each is bound and computed once.
    fn rewrite_expression(
        &self,
        names: &Names<'_>,
        expression: &mut ParsedExpression,
        folding: Folding,
    ) -> Result<Rewritten> {
        let mut reference = Reference::NOTHING;
        let mut foldable = Vec::new();
        for_each_child(expression, |child| {
            foldable.push(match self.rewrite_expression(names, child, Folding::All)? {
                Rewritten::Foldable => true,
                Rewritten::Done(child) => {
                    reference = std::mem::replace(&mut reference, Reference::NOTHING).merge(child);
                    false
                }
            });
            Ok(())
        })?;
        let (own, can_fold) = self.analyze(names, expression)?;
        if can_fold && folding == Folding::All && foldable.iter().all(|foldable| *foldable) {
            return Ok(Rewritten::Foldable);
        }
        let mut foldable = foldable.into_iter();
        for_each_child(expression, |child| {
            if foldable.next() == Some(true) {
                let child = self.fold(names, child)?;
                reference = std::mem::replace(&mut reference, Reference::NOTHING).merge(child);
            }
            Ok(())
        })?;
        let reference = self.judge(reference.merge(own), RemotePart::Expression(expression));
        Ok(Rewritten::Done(reference))
    }

    /// What an expression refers to by itself, without its children, and whether it can be
    /// folded if they can be (`AnalyzeExpression`).
    fn analyze(&self, names: &Names<'_>, expression: &mut ParsedExpression) -> Result<(Reference, bool)> {
        Ok(match &mut expression.kind {
            ParsedExpressionKind::Subquery(subquery) => {
                let reference = self.node(&mut names.child(), &mut subquery.subquery.node)?;
                (reference, false)
            }
            ParsedExpressionKind::Function(function) => self.analyze_function(function)?,
            ParsedExpressionKind::Window(window) => (self.qualification(&window.qualified_name)?, false),
            ParsedExpressionKind::Type(ty) => (self.qualification(&ty.qualified_name)?, false),
            ParsedExpressionKind::ColumnRef(_) if names.has_local_table => (Reference::Other, false),
            ParsedExpressionKind::Constant(_)
            | ParsedExpressionKind::Cast(_)
            | ParsedExpressionKind::Comparison(_)
            | ParsedExpressionKind::Between(_)
            | ParsedExpressionKind::Conjunction(_)
            | ParsedExpressionKind::Operator(_)
            | ParsedExpressionKind::Case(_) => (Reference::NOTHING, true),
            _ => (Reference::NOTHING, false),
        })
    }

    fn analyze_function(&self, function: &FunctionExpression) -> Result<(Reference, bool)> {
        let reference = self.qualification(&function.qualified_name)?;
        let name = &function.qualified_name;
        let entry = self.context.get_entry(
            name.catalog(),
            &name.schema_key(),
            CatalogType::ScalarFunction,
            name.name(),
            true,
        )?;
        let Some(entry) = entry else {
            return Ok((reference, false));
        };
        let is_plain = function.filter.is_none()
            && !function.distinct
            && !function.export_state
            && function.order_bys.orders.is_empty();
        Ok(match &entry.entry.kind {
            // Whether the body is volatile shows when it is bound. A macro from here that is not
            // folded away means nothing to a server.
            EntryKind::Macro(_) => {
                let is_local = self
                    .context
                    .catalog(&entry.catalog)
                    .is_none_or(|catalog| pushdown(catalog).is_none());
                (if is_local { Reference::Other } else { reference }, is_plain)
            }
            // The overload is only known once the call is bound.
            EntryKind::ScalarFunction(set) => {
                let has_stable = set
                    .functions
                    .iter()
                    .any(|overload| overload.stability != Stability::Volatile);
                (reference, is_plain && has_stable)
            }
            _ => (reference, false),
        })
    }

    /// The reference of a name that says its catalog (`CheckCatalogQualification`).
    fn qualification(&self, name: &QualifiedName) -> Result<Reference> {
        let (catalog, _) = self.resolve(name)?;
        if catalog.is_empty() {
            return Ok(Reference::NOTHING);
        }
        Ok(self
            .server_catalog(&catalog)
            .map_or(Reference::Other, Reference::Server))
    }

    /// Replaces an expression by its value.
    fn fold(&self, names: &Names<'_>, expression: &mut ParsedExpression) -> Result<Reference> {
        let constant =
            |expression: &_| Ok(self.judge(Reference::NOTHING, RemotePart::Expression(expression)));
        if matches!(expression.kind, ParsedExpressionKind::Constant(_)) {
            return constant(expression);
        }
        match self.value_of(expression)? {
            Folded::Value(value) => {
                *expression = value;
                constant(expression)
            }
            Folded::No => self.expression_in(names, expression, Folding::Children),
            // The statement stays here, where it fails with the message of the client.
            Folded::Fails => Ok(Reference::Other),
        }
    }

    fn value_of(&self, expression: &ParsedExpression) -> Result<Folded> {
        let mut binder = Binder::new(self.binder.context.clone())?;
        // Binding fails for an expression that is not constant.
        let bound =
            ConstantBinder::new(&mut binder, None, "remote pushdown").bind(&mut expression.clone(), true);
        let Ok(bound) = bound else {
            return Ok(Folded::No);
        };
        if bound.has_parameter() || bound.has_subquery() || bound.is_volatile() {
            return Ok(Folded::No);
        }
        // A prepared statement computes the likes of `now()` again each time it runs.
        if binder.properties().always_require_rebind || bound.requires_rebind() {
            self.binder.set_always_require_rebind();
        }
        let Ok(value) = self.context.evaluator.evaluate_scalar(&bound) else {
            return Ok(Folded::Fails);
        };
        let mut folded = ParsedExpression::from_value(&value)?;
        // A column of the result keeps the name it would have had.
        folded.alias = if expression.alias.is_empty() {
            expression.to_sql_bytes()
        } else {
            expression.alias.clone()
        };
        folded.query_location = expression.query_location;
        Ok(Folded::Value(folded))
    }
}

/// Calls `visit` with the expressions directly in `expression`, but not with what is in a
/// subquery (`ParsedExpressionIterator::EnumerateChildren`).
fn for_each_child(
    expression: &mut ParsedExpression,
    visit: impl FnMut(&mut ParsedExpression) -> Result<()>,
) -> Result<()> {
    struct Children<F> {
        visit: F,
        result: Result<()>,
    }
    impl<F: FnMut(&mut ParsedExpression) -> Result<()>> VisitorMut for Children<F> {
        fn visit_expression(&mut self, expression: &mut ParsedExpression) {
            if self.result.is_ok() {
                self.result = (self.visit)(expression);
            }
        }
        fn visit_query_node(&mut self, _: &mut QueryNode) {}
        fn visit_table_ref(&mut self, _: &mut TableRef) {}
    }
    let mut children = Children {
        visit,
        result: Ok(()),
    };
    walk_expression(&mut children, expression);
    children.result
}
