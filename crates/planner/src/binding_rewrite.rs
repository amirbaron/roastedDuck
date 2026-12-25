//! Binding replacement with its projection-layout invariants (DuckDB 2.0.1's
//! `optimizer/column_binding_replacer.cpp` and `planner/subquery/column_binding_layout.hpp`).
//!
//! Decorrelation and the delim-join CTE rewrite change the output of a subtree: they wrap
//! it, replace it or append correlated columns to it. A [`BindingReplacementGraph`]
//! records which old binding now lives at which new one; [`ColumnBindingRewrite`] applies
//! such a graph to the operator above a rewritten child, keeping that operator's
//! projection map pointing at the same columns.

use std::collections::{HashMap, HashSet};

use roastedduck_common::{Error, Result};
use roastedduck_types::LogicalType;

use crate::ColumnBinding;
use crate::binder::{Binder, CorrelatedColumns};
use crate::expression::{Expression, ExpressionKind};
use crate::operator::{LogicalKind, LogicalOperator};

fn binding_string(binding: ColumnBinding) -> String {
    format!("#[{}.{}]", binding.table_index, binding.column_index)
}

fn bindings_string(bindings: &[ColumnBinding]) -> String {
    let parts: Vec<String> = bindings.iter().map(|binding| binding_string(*binding)).collect();
    parts.join(", ")
}

/// The positions of a list of bindings (DuckDB's `ColumnBindingLayout`).
#[derive(Clone, Debug)]
pub struct ColumnBindingLayout {
    pub bindings: Vec<ColumnBinding>,
    pub positions: HashMap<ColumnBinding, usize>,
    error_context: &'static str,
}

impl ColumnBindingLayout {
    pub fn new(bindings: Vec<ColumnBinding>) -> Self {
        Self::with_context(bindings, "output layout")
    }

    pub fn with_context(bindings: Vec<ColumnBinding>, error_context: &'static str) -> Self {
        let mut positions = HashMap::with_capacity(bindings.len());
        for (i, binding) in bindings.iter().enumerate() {
            positions.insert(*binding, i);
        }
        Self {
            bindings,
            positions,
            error_context,
        }
    }

    pub fn position(&self, binding: ColumnBinding) -> Result<usize> {
        self.positions.get(&binding).copied().ok_or_else(|| {
            Error::internal(format!(
                "Could not find binding {} in {}",
                binding_string(binding),
                self.error_context
            ))
        })
    }

    pub fn contains(&self, binding: ColumnBinding) -> bool {
        self.positions.contains_key(&binding)
    }

    pub fn create_projection_map(&self, projected: &[ColumnBinding]) -> Result<Vec<u64>> {
        projected
            .iter()
            .map(|binding| self.position(*binding).map(|position| position as u64))
            .collect()
    }

    pub fn has_same_layout(&self, other: &[ColumnBinding]) -> bool {
        self.bindings == other
    }

    pub fn has_same_bindings(&self, other: &[ColumnBinding]) -> bool {
        if self.bindings.len() != other.len() {
            return false;
        }
        let mut seen = HashSet::with_capacity(other.len());
        other
            .iter()
            .all(|binding| seen.insert(*binding) && self.positions.contains_key(binding))
    }

    pub fn project_bindings(&self, projection_map: &[u64]) -> Result<Vec<ColumnBinding>> {
        if projection_map.is_empty() {
            return Ok(self.bindings.clone());
        }
        projection_map
            .iter()
            .map(|&index| {
                self.bindings.get(index as usize).copied().ok_or_else(|| {
                    Error::internal(format!("Invalid projection index in {}", self.error_context))
                })
            })
            .collect()
    }
}

/// One binding moved to another, optionally with a new type (DuckDB's
/// `ReplacementBinding`).
#[derive(Clone, Debug, PartialEq)]
pub struct ReplacementBinding {
    pub old_binding: ColumnBinding,
    pub new_binding: ColumnBinding,
    pub new_type: Option<LogicalType>,
}

impl ReplacementBinding {
    pub const fn new(old_binding: ColumnBinding, new_binding: ColumnBinding) -> Self {
        Self {
            old_binding,
            new_binding,
            new_type: None,
        }
    }
}

/// A validated graph of direct binding replacement edges, resolved transitively and
/// independently of insertion order (DuckDB's `BindingReplacementGraph`).
#[derive(Clone, Debug, Default)]
pub struct BindingReplacementGraph {
    replacement_bindings: Vec<ReplacementBinding>,
    binding_slots: HashMap<ColumnBinding, usize>,
}

impl BindingReplacementGraph {
    pub fn is_empty(&self) -> bool {
        self.replacement_bindings.is_empty()
    }

    pub fn iter(&self) -> std::slice::Iter<'_, ReplacementBinding> {
        self.replacement_bindings.iter()
    }

    /// The direct replacement edge of a binding.
    pub fn find(&self, old_binding: ColumnBinding) -> Option<&ReplacementBinding> {
        self.binding_slots
            .get(&old_binding)
            .map(|&slot| &self.replacement_bindings[slot])
    }

    fn resolve_replacement(&self, binding: ColumnBinding) -> Result<ReplacementBinding> {
        let mut result = ReplacementBinding::new(binding, binding);
        let mut visited = HashSet::new();
        while visited.insert(result.new_binding) {
            let Some(replacement) = self.find(result.new_binding) else {
                return Ok(result);
            };
            result.new_binding = replacement.new_binding;
            if let Some(new_type) = &replacement.new_type {
                result.new_type = Some(new_type.clone());
            }
        }
        Err(Error::internal("Cyclic column binding replacements"))
    }

    /// Where `binding` ends up (DuckDB's `Resolve`). A cycle, which `add` refuses, resolves
    /// to the binding itself.
    pub fn resolve(&self, binding: ColumnBinding) -> ColumnBinding {
        self.resolve_replacement(binding)
            .map_or(binding, |replacement| replacement.new_binding)
    }

    pub fn try_add(&mut self, replacement: &ReplacementBinding) -> Result<bool> {
        let resolved_new = self.resolve_replacement(replacement.new_binding)?;
        if replacement.old_binding == resolved_new.new_binding {
            return Ok(replacement.old_binding == replacement.new_binding);
        }
        if let Some(&slot) = self.binding_slots.get(&replacement.old_binding) {
            let existing = &mut self.replacement_bindings[slot];
            if existing.new_binding != replacement.new_binding {
                return Ok(false);
            }
            if let (Some(existing_type), Some(new_type)) = (&existing.new_type, &replacement.new_type)
                && existing_type != new_type
            {
                return Ok(false);
            }
            if existing.new_type.is_none() && replacement.new_type.is_some() {
                existing.new_type.clone_from(&replacement.new_type);
            }
            return Ok(true);
        }
        self.binding_slots
            .insert(replacement.old_binding, self.replacement_bindings.len());
        self.replacement_bindings.push(replacement.clone());
        Ok(true)
    }

    pub fn add_replacement(&mut self, replacement: &ReplacementBinding) -> Result<()> {
        if !self.try_add(replacement)? {
            return Err(Error::internal(format!(
                "Conflicting or cyclic column binding replacement for {}",
                binding_string(replacement.old_binding)
            )));
        }
        Ok(())
    }

    pub fn add(&mut self, old_binding: ColumnBinding, new_binding: ColumnBinding) -> Result<()> {
        self.add_replacement(&ReplacementBinding::new(old_binding, new_binding))
    }

    pub fn merge(&mut self, replacements: &Self) -> Result<()> {
        for replacement in &replacements.replacement_bindings {
            self.add_replacement(replacement)?;
        }
        Ok(())
    }

    /// Adds the resolved edges to a replacer (DuckDB's `AddTo`).
    pub fn add_to(&self, replacer: &mut ColumnBindingReplacer) -> Result<()> {
        for replacement in &self.replacement_bindings {
            let resolved = self.resolve_replacement(replacement.old_binding)?;
            replacer.replacement_bindings.push(ReplacementBinding {
                old_binding: replacement.old_binding,
                new_binding: resolved.new_binding,
                new_type: resolved.new_type,
            });
        }
        Ok(())
    }

    /// The graph collapsed to single edges that resolve into `boundary` (DuckDB's
    /// `ScopedToBoundary`).
    pub fn scoped_to_boundary(&self, boundary: &[ColumnBinding]) -> Result<Self> {
        let boundary_bindings: HashSet<ColumnBinding> = boundary.iter().copied().collect();
        let mut result = Self::default();
        for replacement in &self.replacement_bindings {
            let Some(mut resolved) =
                try_resolve_to_output(replacement.new_binding, &boundary_bindings, self)?
            else {
                continue;
            };
            resolved.old_binding = replacement.old_binding;
            if replacement.new_type.is_some() && resolved.new_type.is_none() {
                resolved.new_type.clone_from(&replacement.new_type);
            }
            if resolved.old_binding == resolved.new_binding {
                continue;
            }
            result.add_replacement(&resolved)?;
        }
        Ok(result)
    }
}

impl<'a> IntoIterator for &'a BindingReplacementGraph {
    type Item = &'a ReplacementBinding;
    type IntoIter = std::slice::Iter<'a, ReplacementBinding>;

    fn into_iter(self) -> Self::IntoIter {
        self.replacement_bindings.iter()
    }
}

/// Follows `replacements` from `binding` until a binding of `new_bindings` (DuckDB's
/// `TryResolveToOutput`); `None` if the chain leaves the graph first.
fn try_resolve_to_output(
    binding: ColumnBinding,
    new_bindings: &HashSet<ColumnBinding>,
    replacements: &BindingReplacementGraph,
) -> Result<Option<ReplacementBinding>> {
    let mut result = ReplacementBinding::new(binding, binding);
    let mut visited = HashSet::new();
    while !new_bindings.contains(&result.new_binding) {
        if !visited.insert(result.new_binding) {
            return Err(Error::internal("Cyclic column binding replacements"));
        }
        let Some(next) = replacements.find(result.new_binding) else {
            return Ok(None);
        };
        result.new_binding = next.new_binding;
        if let Some(new_type) = &next.new_type {
            result.new_type = Some(new_type.clone());
        }
    }
    Ok(Some(result))
}

/// Replaces the bindings of column references (DuckDB's `ColumnBindingReplacer`; with
/// `correlated` set, its `CorrelatedColumnBindingReplacer`, which also rewrites the
/// correlated columns of dependent joins, CTEs and subqueries and the plans of subqueries).
#[derive(Clone, Debug, Default)]
pub struct ColumnBindingReplacer {
    pub replacement_bindings: Vec<ReplacementBinding>,
    /// Do not visit the subtree of the operator with this node id.
    pub stop_operator: Option<u64>,
    pub correlated: bool,
    replacement_index: HashMap<ColumnBinding, usize>,
    use_index: bool,
}

impl ColumnBindingReplacer {
    pub fn correlated() -> Self {
        Self {
            correlated: true,
            ..Self::default()
        }
    }

    /// Adds replacements by position (DuckDB's `AddReplacements`).
    pub fn add_replacements(
        &mut self,
        old_bindings: &[ColumnBinding],
        new_bindings: &[ColumnBinding],
    ) -> Result<()> {
        if old_bindings.len() != new_bindings.len() {
            return Err(Error::internal(
                "Column binding replacement lists must have the same size",
            ));
        }
        for (old, new) in old_bindings.iter().zip(new_bindings) {
            if old != new {
                self.replacement_bindings
                    .push(ReplacementBinding::new(*old, *new));
            }
        }
        Ok(())
    }

    /// Indexes the replacements when sequential application cannot chain them (DuckDB's
    /// `BuildIndex`).
    pub fn build_index(&mut self) {
        self.replacement_index.clear();
        self.use_index = false;
        let mut index = HashMap::with_capacity(self.replacement_bindings.len());
        for (i, replacement) in self.replacement_bindings.iter().enumerate() {
            index.entry(replacement.old_binding).or_insert(i);
        }
        if self
            .replacement_bindings
            .iter()
            .any(|replacement| index.contains_key(&replacement.new_binding))
        {
            return;
        }
        self.replacement_index = index;
        self.use_index = true;
    }

    /// Applies the replacements to one binding and its type (DuckDB's `Replace`).
    pub fn replace(&self, binding: &mut ColumnBinding, mut ty: Option<&mut LogicalType>) {
        if self.use_index {
            if let Some(&slot) = self.replacement_index.get(binding) {
                let replacement = &self.replacement_bindings[slot];
                *binding = replacement.new_binding;
                if let (Some(new_type), Some(ty)) = (&replacement.new_type, ty) {
                    *ty = new_type.clone();
                }
            }
            return;
        }
        for replacement in &self.replacement_bindings {
            if *binding != replacement.old_binding {
                continue;
            }
            *binding = replacement.new_binding;
            if let (Some(new_type), Some(ty)) = (&replacement.new_type, ty.as_deref_mut()) {
                *ty = new_type.clone();
            }
        }
    }

    fn replace_correlated_columns(&self, columns: &mut CorrelatedColumns) {
        for column in columns.iter_mut() {
            self.replace(&mut column.binding, Some(&mut column.logical_type));
        }
    }

    /// Rewrites `op` and its subtree, children first (DuckDB's `VisitOperator`).
    pub fn visit_operator(&self, op: &mut LogicalOperator, binder: Option<&Binder>) {
        if self.stop_operator == Some(op.node_id()) {
            return;
        }
        roastedduck_common::stack::grow(|| {
            for child in &mut op.children {
                self.visit_operator(child, binder);
            }
        });
        self.visit_operator_bindings(op, binder);
    }

    /// Rewrites the bindings `op` owns without visiting its children (DuckDB's
    /// `VisitOperatorBindings`). The binder's registry of CTE correlated columns follows
    /// the CTE's own.
    pub fn visit_operator_bindings(&self, op: &mut LogicalOperator, binder: Option<&Binder>) {
        if self.correlated {
            match &mut op.kind {
                LogicalKind::DependentJoin(join) => {
                    self.replace_correlated_columns(&mut join.correlated_columns);
                }
                LogicalKind::RecursiveCte {
                    table_index,
                    correlated_columns,
                    ..
                }
                | LogicalKind::MaterializedCte {
                    table_index,
                    correlated_columns,
                    ..
                } => {
                    self.replace_correlated_columns(correlated_columns);
                    if let Some(binder) = binder {
                        binder.update_recursive_cte(*table_index, correlated_columns);
                    }
                }
                _ => {}
            }
        }
        op.for_each_expression_mut(|expression| self.visit_expression(expression, binder));
    }

    /// Rewrites the column references of `expression` (DuckDB's `VisitReplace` over the
    /// expression tree).
    pub fn visit_expression(&self, expression: &mut Expression, binder: Option<&Binder>) {
        match &mut expression.kind {
            ExpressionKind::ColumnRef(column) => {
                let mut new_type = None;
                if self.use_index {
                    if let Some(&slot) = self.replacement_index.get(&column.binding) {
                        let replacement = &self.replacement_bindings[slot];
                        column.binding = replacement.new_binding;
                        new_type.clone_from(&replacement.new_type);
                    }
                } else {
                    for replacement in &self.replacement_bindings {
                        if column.binding != replacement.old_binding {
                            continue;
                        }
                        column.binding = replacement.new_binding;
                        if replacement.new_type.is_some() {
                            new_type.clone_from(&replacement.new_type);
                        }
                    }
                }
                if let Some(new_type) = new_type {
                    expression.return_type = new_type;
                }
                return;
            }
            ExpressionKind::Subquery(subquery) if self.correlated => {
                self.replace_correlated_columns(&mut subquery.binder.correlated_columns);
                self.visit_operator(&mut subquery.subquery.plan, binder);
            }
            _ => {}
        }
        roastedduck_common::stack::grow(|| {
            expression.for_each_child_mut(|child| self.visit_expression(child, binder));
        });
    }
}

/// The projection map of `op` for child `child_index` (DuckDB's
/// `LogicalOperatorVisitor::GetProjectionMap`).
pub fn projection_map_mut(op: &mut LogicalOperator, child_index: usize) -> Option<&mut Vec<u64>> {
    let (left, right) = match &mut op.kind {
        LogicalKind::ComparisonJoin(join) => (&mut join.left_projection_map, &mut join.right_projection_map),
        LogicalKind::AnyJoin {
            left_projection_map,
            right_projection_map,
            ..
        } => (left_projection_map, right_projection_map),
        LogicalKind::DependentJoin(join) => (
            &mut join.join.left_projection_map,
            &mut join.join.right_projection_map,
        ),
        LogicalKind::Order { projection_map, .. } | LogicalKind::Filter { projection_map } => {
            return Some(projection_map);
        }
        _ => return None,
    };
    Some(if child_index == 0 { left } else { right })
}

/// Points `projection_map`, which selected columns of a child whose output was
/// `child_bindings_before`, at the same bindings in `child_bindings_after`; a binding the
/// child no longer outputs clears the map, so that the operator emits every column of the
/// child (DuckDB's `LogicalOperatorVisitor::RemapProjectionMap`).
pub fn remap_projection_map(
    projection_map: &mut Vec<u64>,
    child_bindings_before: &[ColumnBinding],
    child_bindings_after: &[ColumnBinding],
) {
    if projection_map.is_empty() || child_bindings_before == child_bindings_after {
        return;
    }
    let mut new_map = Vec::with_capacity(projection_map.len());
    for &index in projection_map.iter() {
        let position = child_bindings_before
            .get(index as usize)
            .and_then(|desired| child_bindings_after.iter().position(|after| after == desired));
        let Some(position) = position else {
            projection_map.clear();
            return;
        };
        new_map.push(position as u64);
    }
    *projection_map = new_map;
}

/// Runs `visit` on child `child_index` of `op` and keeps `op`'s projection map over that
/// child pointing at the same bindings (DuckDB's
/// `LogicalOperatorVisitor::VisitChildOfOperatorWithProjectionMap`).
pub fn visit_child_with_projection_map<T>(
    op: &mut LogicalOperator,
    child_index: usize,
    visit: impl FnOnce(&mut LogicalOperator) -> T,
) -> T {
    let has_map = projection_map_mut(op, child_index).is_some_and(|map| !map.is_empty());
    if !has_map {
        return visit(&mut op.children[child_index]);
    }
    let before = op.children[child_index].column_bindings();
    let result = visit(&mut op.children[child_index]);
    let after = op.children[child_index].column_bindings();
    if let Some(map) = projection_map_mut(op, child_index) {
        remap_projection_map(map, &before, &after);
    }
    result
}

/// A side of a join that replaces the join, selecting the columns the join emitted of it
/// (DuckDB's `LogicalJoin::PromoteJoinSide`): a filter without conditions carries the
/// projection map, so the output keeps its layout.
pub fn promote_join_side(child: LogicalOperator, projection_map: Vec<u64>) -> Result<LogicalOperator> {
    if projection_map.is_empty() {
        return Ok(child);
    }
    let estimated_cardinality = child.estimated_cardinality;
    let mut filter = LogicalOperator::new(LogicalKind::Filter { projection_map }).with_children(vec![child]);
    filter.estimated_cardinality = estimated_cardinality;
    filter.resolve_operator_types()?;
    Ok(filter)
}

/// Whether `op` selects columns of its children through a projection map (DuckDB's
/// `HasProjectionMap`).
pub fn has_projection_map(op: &LogicalOperator) -> bool {
    match &op.kind {
        LogicalKind::ComparisonJoin(join) => {
            !join.left_projection_map.is_empty() || !join.right_projection_map.is_empty()
        }
        LogicalKind::AnyJoin {
            left_projection_map,
            right_projection_map,
            ..
        } => !left_projection_map.is_empty() || !right_projection_map.is_empty(),
        LogicalKind::DependentJoin(join) => {
            !join.join.left_projection_map.is_empty() || !join.join.right_projection_map.is_empty()
        }
        LogicalKind::Order { projection_map, .. } | LogicalKind::Filter { projection_map } => {
            !projection_map.is_empty()
        }
        _ => false,
    }
}

/// Applies binding replacements together with their projection-layout invariants
/// (DuckDB's `ColumnBindingRewrite`).
#[derive(Debug)]
pub struct ColumnBindingRewrite;

impl ColumnBindingRewrite {
    fn remap_projection_map_strict(
        projection_map: &mut Vec<u64>,
        child_bindings_before: &[ColumnBinding],
        child_bindings_after: &[ColumnBinding],
    ) -> Result<()> {
        let selected: Vec<ColumnBinding> = if projection_map.is_empty() {
            child_bindings_before.to_vec()
        } else {
            projection_map
                .iter()
                .map(|&index| {
                    child_bindings_before.get(index as usize).copied().ok_or_else(|| {
                        Error::internal(format!(
                            "Projection map references column {index} in a child with {} columns",
                            child_bindings_before.len()
                        ))
                    })
                })
                .collect::<Result<_>>()?
        };
        if selected == child_bindings_after {
            projection_map.clear();
            return Ok(());
        }
        let mut new_map = Vec::with_capacity(selected.len());
        for binding in &selected {
            let position = child_bindings_after
                .iter()
                .position(|after| after == binding)
                .ok_or_else(|| {
                    Error::internal(format!(
                        "Binding rewrite lost projected child binding {} (selected {}, child output {})",
                        binding_string(*binding),
                        bindings_string(&selected),
                        bindings_string(child_bindings_after)
                    ))
                })?;
            new_map.push(position as u64);
        }
        *projection_map = new_map;
        Ok(())
    }

    /// Applies a complete graph to the bindings `op` owns (DuckDB's
    /// `ApplyToOperatorBindings`).
    pub fn apply_to_operator_bindings(
        op: &mut LogicalOperator,
        replacements: &BindingReplacementGraph,
        binder: Option<&Binder>,
    ) -> Result<()> {
        if replacements.is_empty() {
            return Ok(());
        }
        let mut replacer = ColumnBindingReplacer::correlated();
        replacements.add_to(&mut replacer)?;
        replacer.build_index();
        replacer.visit_operator_bindings(op, binder);
        Ok(())
    }

    /// Verifies that every previous output binding still reaches the new output (DuckDB's
    /// `ValidateOutput`).
    pub fn validate_output(
        old_output: &[ColumnBinding],
        new_output: &[ColumnBinding],
        replacements: &BindingReplacementGraph,
    ) -> Result<()> {
        let new_bindings: HashSet<ColumnBinding> = new_output.iter().copied().collect();
        for binding in old_output {
            if try_resolve_to_output(*binding, &new_bindings, replacements)?.is_none() {
                return Err(Error::internal(format!(
                    "Binding rewrite lost output binding {} (resolved to {}, output {})",
                    binding_string(*binding),
                    binding_string(replacements.resolve(*binding)),
                    bindings_string(new_output)
                )));
            }
        }
        Ok(())
    }

    /// Rewrites child `child_index` of `op` with `rewrite`, keeping `op`'s selection of
    /// that child (DuckDB's `RewriteChild`).
    pub fn rewrite_child(
        op: &mut LogicalOperator,
        child_index: usize,
        binder: Option<&Binder>,
        rewrite: impl FnOnce(&mut LogicalOperator, &mut BindingReplacementGraph) -> Result<()>,
    ) -> Result<()> {
        if child_index >= op.children.len() {
            return Err(Error::internal(format!(
                "Binding rewrite child index {child_index} out of range"
            )));
        }
        let old_child_bindings = op.children[child_index].column_bindings();
        if let Some(projection_map) = projection_map_mut(op, child_index)
            && projection_map.is_empty()
        {
            // Freeze the implicit selection before the child's layout changes.
            projection_map.extend(0..old_child_bindings.len() as u64);
        }
        let mut replacements = BindingReplacementGraph::default();
        rewrite(&mut op.children[child_index], &mut replacements)?;
        if projection_map_mut(op, child_index).is_some()
            && old_child_bindings.is_empty()
            && !op.children[child_index].column_bindings().is_empty()
        {
            return Err(Error::internal(
                "Child rewrite cannot preserve an empty implicit projection",
            ));
        }
        Self::apply_to_child(op, child_index, old_child_bindings, &replacements, binder)
    }

    /// Applies the output-boundary view of a complete graph to one parent-child edge
    /// (DuckDB's `ApplyToChild`).
    pub fn apply_to_child(
        op: &mut LogicalOperator,
        child_index: usize,
        mut old_child_bindings: Vec<ColumnBinding>,
        replacements: &BindingReplacementGraph,
        binder: Option<&Binder>,
    ) -> Result<()> {
        if child_index >= op.children.len() {
            return Err(Error::internal(format!(
                "Binding rewrite child index {child_index} out of range"
            )));
        }
        let new_child_bindings = op.children[child_index].column_bindings();
        let new_bindings: HashSet<ColumnBinding> = new_child_bindings.iter().copied().collect();
        // ScopeToOutput: the edges whose old binding left the child's output, resolved to it.
        let mut replacer = ColumnBindingReplacer::correlated();
        for replacement in replacements {
            if new_bindings.contains(&replacement.old_binding) {
                continue;
            }
            if let Some(resolved) =
                try_resolve_to_output(replacement.old_binding, &new_bindings, replacements)?
            {
                replacer.replacement_bindings.push(resolved);
            }
        }
        replacer.build_index();
        for binding in &mut old_child_bindings {
            if !new_bindings.contains(binding)
                && replacements.find(*binding).is_some()
                && try_resolve_to_output(*binding, &new_bindings, replacements)?.is_none()
            {
                return Err(Error::internal(format!(
                    "Binding rewrite moved child binding {} outside rewritten child output {}",
                    binding_string(*binding),
                    bindings_string(&new_child_bindings)
                )));
            }
            replacer.replace(binding, None);
        }
        if has_projection_map(op)
            && let Some(projection_map) = projection_map_mut(op, child_index)
        {
            Self::remap_projection_map_strict(projection_map, &old_child_bindings, &new_child_bindings)?;
        }
        if replacer.replacement_bindings.is_empty() {
            return Ok(());
        }
        if matches!(op.kind, LogicalKind::DependentJoin(_)) && child_index == 0 {
            replacer.stop_operator = Some(op.children[child_index].node_id());
            replacer.visit_operator(op, binder);
        } else {
            replacer.visit_operator_bindings(op, binder);
        }
        Ok(())
    }
}
