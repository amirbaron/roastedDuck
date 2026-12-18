//! DuckDB 2.0.1's logical plan verifier (`src/planner/logical_plan_verifier.cpp`): every
//! column reference of an operator must name a column its input produces, with that
//! column's type, and no two operators may introduce the same table index.
//!
//! It runs under `debug_verify_column_bindings` after binding, after decorrelation and
//! after every optimizer pass (`LogicalPlanVerifier::Verify`, an internal error on the
//! first issue), and always before a plan is exported to SQL (`VerifyAlways`).

use std::collections::HashSet;

use roastedduck_ast::JoinType;
use roastedduck_common::{Error, Result};
use roastedduck_types::LogicalType;

use crate::ColumnBinding;
use crate::expression::{Expression, ExpressionKind};
use crate::generated::enums::LogicalOperatorType;
use crate::operator::{LogicalKind, LogicalOperator};

/// `LogicalPlanVerificationIssueCode`, the codes the verifier and the SQL exporter raise.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerificationIssueCode {
    InvalidBinding,
    TypeMismatch,
    InternalInvariant,
    UnsupportedOperator,
    UnsupportedExpression,
    UnsupportedFunction,
    UnsupportedSource,
    UnsupportedExtension,
    UnsupportedExportFeature,
}

/// What an issue is about, when the message alone does not say it
/// (`LogicalPlanVerificationConstructIdentity`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerificationConstruct {
    /// A table function the exporter cannot render (`SOURCE_FUNCTION`); `logical_source` is
    /// the identity of sources that are not table functions.
    SourceFunction(String),
}

/// One finding (`LogicalPlanVerificationIssue`).
#[derive(Clone, Debug)]
pub struct VerificationIssue {
    pub code: VerificationIssueCode,
    pub message: String,
    pub construct: Option<VerificationConstruct>,
}

impl VerificationIssue {
    pub fn new(code: VerificationIssueCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            construct: None,
        }
    }
}

/// `LogicalPlanVerifier`: `VerifyAlways` collects every issue of the plan.
#[derive(Debug, Default)]
struct PlanVerifier {
    bindings: Vec<ColumnBinding>,
    /// Empty when the types of the current bindings are not checked.
    types: Vec<LogicalType>,
    issues: Vec<VerificationIssue>,
}

/// `CombineJoinTypes`: the types of both sides, or none when either side skipped them.
fn combine_join_types(
    left_bindings: &[ColumnBinding],
    left_types: &[LogicalType],
    right_bindings: &[ColumnBinding],
    right_types: &[LogicalType],
) -> Vec<LogicalType> {
    if (left_types.is_empty() && !left_bindings.is_empty()) || (right_types.is_empty() && !right_bindings.is_empty())
    {
        return Vec::new();
    }
    left_types.iter().chain(right_types).cloned().collect()
}

impl PlanVerifier {
    fn set_output(&mut self, op: &LogicalOperator) {
        self.bindings = op.column_bindings();
        self.types.clone_from(&op.types);
    }

    fn visit_children(&mut self, op: &LogicalOperator) {
        for child in &op.children {
            self.visit_operator(child);
        }
    }

    fn visit_expressions(&mut self, op: &LogicalOperator) {
        op.for_each_expression(|expression| self.visit_expression(expression));
    }

    /// `ColumnBindingResolver::VisitOperator` in verification mode.
    fn visit_operator(&mut self, op: &LogicalOperator) {
        match &op.kind {
            LogicalKind::ComparisonJoin(join)
                if matches!(
                    op.operator_type(),
                    LogicalOperatorType::LogicalComparisonJoin | LogicalOperatorType::LogicalAsofJoin
                ) =>
            {
                self.visit_operator(&op.children[0]);
                let left_bindings = self.bindings.clone();
                let left_types = self.types.clone();
                for condition in &join.conditions {
                    self.visit_expression(&condition.left);
                }
                for expression in &join.duplicate_eliminated_columns {
                    self.visit_expression(expression);
                }
                self.visit_operator(&op.children[1]);
                let right_bindings = self.bindings.clone();
                let right_types = self.types.clone();
                for condition in &join.conditions {
                    self.visit_expression(&condition.right);
                }
                if let Some(predicate) = &join.predicate {
                    self.types = combine_join_types(&left_bindings, &left_types, &right_bindings, &right_types);
                    self.bindings = left_bindings.into_iter().chain(right_bindings).collect();
                    self.visit_expression(predicate);
                }
                self.set_output(op);
            }
            LogicalKind::ComparisonJoin(join) => {
                // LOGICAL_DELIM_JOIN: the duplicate-eliminated side first.
                let flipped = join.delim_flipped;
                let (delim_side, other_side) = if flipped { (1, 0) } else { (0, 1) };
                self.visit_operator(&op.children[delim_side]);
                let delim_bindings = self.bindings.clone();
                let delim_types = self.types.clone();
                for condition in &join.conditions {
                    self.visit_expression(if flipped { &condition.right } else { &condition.left });
                }
                for expression in &join.duplicate_eliminated_columns {
                    self.visit_expression(expression);
                }
                self.visit_operator(&op.children[other_side]);
                let other_bindings = self.bindings.clone();
                let other_types = self.types.clone();
                for condition in &join.conditions {
                    self.visit_expression(if flipped { &condition.left } else { &condition.right });
                }
                if let Some(predicate) = &join.predicate {
                    let (left_bindings, left_types, right_bindings, right_types) = if flipped {
                        (other_bindings, other_types, delim_bindings, delim_types)
                    } else {
                        (delim_bindings, delim_types, other_bindings, other_types)
                    };
                    self.types = combine_join_types(&left_bindings, &left_types, &right_bindings, &right_types);
                    self.bindings = left_bindings.into_iter().chain(right_bindings).collect();
                    self.visit_expression(predicate);
                }
                self.set_output(op);
            }
            LogicalKind::AnyJoin { join_type, .. } => {
                self.visit_children(op);
                self.set_output(op);
                if matches!(join_type, JoinType::Semi | JoinType::Anti) {
                    self.bindings.extend(op.children[1].column_bindings());
                    self.types.extend(op.children[1].types.iter().cloned());
                }
                self.visit_expressions(op);
                self.set_output(op);
            }
            LogicalKind::Get(_) => {
                // The input of a table in-out function is not visited (`LOGICAL_GET`).
                self.set_output(op);
                self.visit_expressions(op);
            }
            LogicalKind::RecursiveCte { .. } => {
                self.visit_children(op);
                self.bindings = op.column_bindings();
                self.types.clear();
                self.visit_expressions(op);
                self.types.clone_from(&op.types);
            }
            LogicalKind::CreateIndex(_) => {
                // The key expressions reference the table's columns by position.
                self.bindings.clear();
                self.types.clear();
            }
            _ => {
                self.visit_children(op);
                self.visit_expressions(op);
                self.set_output(op);
            }
        }
    }

    /// `LogicalPlanVerifier::VisitReplace` of a column reference, recursing elsewhere.
    fn visit_expression(&mut self, expression: &Expression) {
        if let ExpressionKind::ColumnRef(column) = &expression.kind {
            if column.depth != 0 {
                return;
            }
            let binding = column.binding;
            let Some(index) = self.bindings.iter().position(|candidate| *candidate == binding) else {
                self.issues.push(VerificationIssue::new(
                    VerificationIssueCode::InvalidBinding,
                    format!(
                        "Failed to bind column reference {} [table={}, column={}] against {} bindings",
                        String::from_utf8_lossy(&expression.alias),
                        binding.table_index,
                        binding.column_index,
                        self.bindings.len()
                    ),
                ));
                return;
            };
            if self.types.is_empty() {
                return;
            }
            if self.bindings.len() != self.types.len() {
                self.issues.push(VerificationIssue::new(
                    VerificationIssueCode::InternalInvariant,
                    format!(
                        "Failed to bind column reference {} [table={}, column={}]: inequal num bindings/types \
                         ({} != {})",
                        String::from_utf8_lossy(&expression.alias),
                        binding.table_index,
                        binding.column_index,
                        self.bindings.len(),
                        self.types.len()
                    ),
                ));
                return;
            }
            let expected = &self.types[index];
            if !expected.is_complete() || !expression.return_type.is_complete() {
                self.issues.push(VerificationIssue::new(
                    VerificationIssueCode::InternalInvariant,
                    format!(
                        "Failed to bind column reference {} [table={}, column={}]: expected and actual types must \
                         be complete",
                        String::from_utf8_lossy(&expression.alias),
                        binding.table_index,
                        binding.column_index
                    ),
                ));
                return;
            }
            if &expression.return_type != expected {
                self.issues.push(VerificationIssue::new(
                    VerificationIssueCode::TypeMismatch,
                    format!(
                        "Failed to bind column reference {} [table={}, column={}]: inequal types ({} != {})",
                        String::from_utf8_lossy(&expression.alias),
                        binding.table_index,
                        binding.column_index,
                        expression.return_type,
                        expected
                    ),
                ));
            }
            return;
        }
        for child in expression.children() {
            self.visit_expression(child);
        }
    }

    /// `VerifyTableIndexes`: children first, each table index introduced once.
    fn verify_table_indexes(&mut self, op: &LogicalOperator, seen: &mut HashSet<u64>) {
        for child in &op.children {
            self.verify_table_indexes(child, seen);
        }
        for (ordinal, index) in op.table_indexes().into_iter().enumerate() {
            if index == u64::MAX {
                self.issues.push(VerificationIssue::new(
                    VerificationIssueCode::InternalInvariant,
                    format!("Invalid table index at ownership ordinal {ordinal}"),
                ));
                continue;
            }
            if !seen.insert(index) {
                self.issues.push(VerificationIssue::new(
                    VerificationIssueCode::InternalInvariant,
                    format!("Duplicate table index \"{index}\" found"),
                ));
            }
        }
    }
}

/// `LogicalPlanVerifier::VerifyAlways`: resolves the operator types of the plan, then
/// collects every binding, type and table index issue.
pub fn verify_always(plan: &mut LogicalOperator) -> std::result::Result<(), Vec<VerificationIssue>> {
    let mut verifier = PlanVerifier::default();
    if let Err(error) = plan.resolve_operator_types() {
        return Err(vec![VerificationIssue::new(
            VerificationIssueCode::InternalInvariant,
            error.raw_message().to_string(),
        )]);
    }
    verifier.visit_operator(plan);
    let mut seen = HashSet::new();
    verifier.verify_table_indexes(plan, &mut seen);
    if verifier.issues.is_empty() {
        Ok(())
    } else {
        Err(verifier.issues)
    }
}

/// `LogicalPlanVerifier::Verify`: under `debug_verify_column_bindings`, the first issue of
/// the plan is an internal error.
pub fn verify(plan: &mut LogicalOperator, enabled: bool) -> Result<()> {
    if !enabled {
        return Ok(());
    }
    verify_always(plan).map_err(|issues| Error::internal(issues[0].message.clone()))
}
