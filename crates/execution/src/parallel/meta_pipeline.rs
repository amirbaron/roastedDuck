//! Splitting a physical plan into pipelines (DuckDB's `MetaPipeline`,
//! `PipelineBuildState` and the operators' `BuildPipelines`).
//!
//! A meta pipeline groups the pipelines that share a sink: its base pipeline, the extra
//! pipelines of `UNION ALL` branches, and the pipelines that scan a join's build side for
//! unmatched rows. A sink's input is built as a child meta pipeline, which completes
//! before the parent pipeline that reads the sink starts.

use std::collections::HashMap;
use std::sync::Arc;

use roastedduck_common::{Error, Result};
use roastedduck_storage::DEFAULT_ROW_GROUP_SIZE;

use super::pipeline::{BATCH_INCREMENT, Pipeline, is_order_dependent};
use crate::operator::PhysicalRef;
use crate::operators::PhysicalUnion;

/// What a meta pipeline computes (DuckDB's `MetaPipelineType`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MetaPipelineType {
    Regular,
    /// The build side of a join.
    JoinBuild,
}

/// A pipeline while the plan is being split.
#[derive(Debug)]
struct PipelineBuild {
    source: Option<PhysicalRef>,
    /// Operators top-down while building; reversed by [`PipelineBuilder::finish`].
    operators: Vec<PhysicalRef>,
    sink: PhysicalRef,
    base_batch_index: u64,
    dependencies: Vec<usize>,
    intra_dependencies: Vec<usize>,
    /// Pipelines that should have pushed all their input before this one starts, to use
    /// less memory. Correctness does not need them (`OPTIONAL_DEPENDENCY`).
    preferred_dependencies: Vec<usize>,
}

/// Whether pipelines wait for others because the result needs it (`FORCE`), or to use
/// less memory where each of them keeps all threads busy (`RESPECT_PARALLELISM`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecursiveDependencyMode {
    Force,
    RespectParallelism,
}

/// The pipelines that feed one sink (DuckDB's `MetaPipeline`).
#[derive(Debug)]
pub(crate) struct MetaPipeline {
    pub kind: MetaPipelineType,
    /// The pipelines, the base pipeline first.
    pub pipelines: Vec<usize>,
    /// The meta pipelines whose sinks this one's pipelines read.
    pub children: Vec<usize>,
    /// The pipeline reading this meta pipeline's sink (none for the root).
    pub parent: Option<usize>,
    next_batch_index: u64,
    /// Pipelines with their own finish event: the sink is finalized after each of them
    /// too (`finish_pipelines`).
    pub finish_pipelines: Vec<usize>,
    /// The pipelines created after a finish pipeline, mapped to it: they finish with it
    /// (`finish_map`).
    pub finish_map: HashMap<usize, usize>,
}

impl MetaPipeline {
    /// DuckDB 2.0.1's pipeline schedule lets small joins publish their
    /// runtime filters without waiting for sibling builds. Large builds
    /// still coordinate memory requirements before they finalize.
    pub(super) fn coordinates_build(
        &self,
        pipelines: &[Arc<Pipeline>],
        estimates: &crate::CardinalityEstimates,
    ) -> bool {
        self.kind == MetaPipelineType::JoinBuild
            && pipelines[self.base()]
                .sink
                .children()
                .get(1)
                .is_some_and(|build| estimates.get(build) >= 1_000_000)
    }

    /// The base pipeline.
    pub fn base(&self) -> usize {
        self.pipelines[0]
    }

    /// Whether `pipeline` has its own finish event (`HasFinishEvent`).
    pub fn has_finish_event(&self, pipeline: usize) -> bool {
        self.finish_pipelines.contains(&pipeline)
    }

    /// The finish pipeline `pipeline` finishes with, if any (`GetFinishGroup`).
    pub fn finish_group(&self, pipeline: usize) -> Option<usize> {
        self.finish_map.get(&pipeline).copied()
    }

    /// Whether the sink is finalized again after `pipeline`'s finish event: a finish
    /// pipeline comes after it.
    pub fn finalizes_again_after(&self, pipeline: usize) -> bool {
        let position = |id: usize| self.pipelines.iter().position(|&p| p == id);
        let Some(current) = position(pipeline) else {
            return false;
        };
        self.finish_pipelines
            .iter()
            .any(|&finish| position(finish).is_some_and(|other| other > current))
    }
}

/// The pipelines and meta pipelines of a plan.
#[derive(Debug)]
pub(crate) struct PipelineGraph {
    pub pipelines: Vec<Arc<Pipeline>>,
    pub meta_pipelines: Vec<MetaPipeline>,
    /// The meta pipeline of the plan's root sink.
    pub root: usize,
    /// Pairs of a pipeline and one that should have pushed all its input first, to use
    /// less memory. The schedule leaves out those that contradict the rest of it.
    pub preferred_order: Vec<(usize, usize)>,
}

impl PipelineGraph {
    /// The root meta pipeline and its descendants, in DuckDB's scheduling order
    /// (`GetMetaPipelines(recursive = true)`: each meta pipeline's children follow it,
    /// each child directly followed by its own descendants).
    pub fn meta_pipelines_in_order(&self) -> Vec<usize> {
        fn children(graph: &PipelineGraph, meta: usize, out: &mut Vec<usize>) {
            for &child in &graph.meta_pipelines[meta].children {
                out.push(child);
                children(graph, child, out);
            }
        }
        let mut out = vec![self.root];
        children(self, self.root, &mut out);
        out
    }
}

/// Builds the pipeline graph of a plan (DuckDB's `PipelineBuildState` plus the
/// `BuildPipelines` methods of the operators).
#[derive(Debug)]
pub(crate) struct PipelineBuilder<'a> {
    pipelines: Vec<PipelineBuild>,
    meta_pipelines: Vec<MetaPipeline>,
    /// The meta pipeline of every sink built so far, by operator address; scans of a
    /// sink's data elsewhere in the plan depend on it (`delim_join_dependencies`,
    /// `cte_dependencies`).
    sink_meta_pipelines: HashMap<usize, usize>,
    preserve_insertion_order: bool,
    estimates: &'a crate::CardinalityEstimates,
    /// The number of threads, if inputs that keep all of them busy run one after another.
    threads: Option<u64>,
    /// The estimated threads of the operators asked for so far, by operator address.
    thread_counts: HashMap<usize, u64>,
}

/// The address identifying an operator.
pub(crate) fn operator_key(op: &PhysicalRef) -> usize {
    Arc::as_ptr(op).cast::<()>() as usize
}

/// Whether `op` or an operator below it is a sink (`ContainsSink`).
fn contains_sink(op: &PhysicalRef) -> bool {
    op.as_sink().is_some() || op.children().iter().any(contains_sink)
}

impl<'a> PipelineBuilder<'a> {
    /// Splits the plan below `root` (a sink, e.g. a result collector) into pipelines.
    /// `threads` is the number of threads, or none for the steps of a recursive CTE, whose
    /// pipelines are not ordered to save memory.
    pub fn build(
        root: &PhysicalRef,
        preserve_insertion_order: bool,
        estimates: &'a crate::CardinalityEstimates,
        operator_limit: u64,
        threads: Option<usize>,
    ) -> Result<PipelineGraph> {
        let mut builder = Self {
            pipelines: Vec::new(),
            meta_pipelines: Vec::new(),
            sink_meta_pipelines: HashMap::new(),
            preserve_insertion_order,
            estimates,
            threads: threads.map(|threads| threads as u64),
            thread_counts: HashMap::new(),
        };
        let input = root
            .children()
            .first()
            .ok_or_else(|| Error::internal("the root operator of a plan must have an input"))?;
        let meta = builder.create_meta_pipeline(Arc::clone(root), MetaPipelineType::Regular, None);
        let base = builder.meta_pipelines[meta].base();
        builder.build_operator(input, base, meta)?;
        builder.finish(meta, operator_limit)
    }

    /// Freezes the pipelines: operators in execution order (`MetaPipeline::Ready`).
    fn finish(self, root: usize, operator_limit: u64) -> Result<PipelineGraph> {
        let preferred_order = self
            .pipelines
            .iter()
            .enumerate()
            .flat_map(|(id, build)| build.preferred_dependencies.iter().map(move |&other| (id, other)))
            .collect();
        let mut pipelines = self
            .pipelines
            .into_iter()
            .map(|mut build| {
                let source = build.source.ok_or_else(|| {
                    Error::internal(format!("pipeline into {} has no source", build.sink.name()))
                })?;
                build.operators.reverse();
                Ok(Arc::new(Pipeline::new(
                    source,
                    build.operators,
                    build.sink,
                    build.base_batch_index,
                    build.dependencies,
                    build.intra_dependencies,
                )))
            })
            .collect::<Result<Vec<_>>>()?;
        super::cte_delivery::select_cte_consumers(
            &mut pipelines,
            &self.meta_pipelines,
            self.estimates,
            operator_limit,
        )?;
        Ok(PipelineGraph {
            pipelines,
            meta_pipelines: self.meta_pipelines,
            root,
            preferred_order,
        })
    }

    /// A meta pipeline for `sink` with an empty base pipeline.
    fn create_meta_pipeline(
        &mut self,
        sink: PhysicalRef,
        kind: MetaPipelineType,
        parent: Option<usize>,
    ) -> usize {
        let id = self.meta_pipelines.len();
        self.sink_meta_pipelines.insert(operator_key(&sink), id);
        self.meta_pipelines.push(MetaPipeline {
            kind,
            pipelines: Vec::new(),
            children: Vec::new(),
            parent,
            next_batch_index: 0,
            finish_pipelines: Vec::new(),
            finish_map: HashMap::new(),
        });
        self.create_pipeline(id, sink);
        id
    }

    /// Adds a pipeline into the meta pipeline's sink (`MetaPipeline::CreatePipeline`).
    fn create_pipeline(&mut self, meta: usize, sink: PhysicalRef) -> usize {
        let id = self.pipelines.len();
        let meta_pipeline = &mut self.meta_pipelines[meta];
        let base_batch_index = BATCH_INCREMENT * meta_pipeline.next_batch_index;
        meta_pipeline.next_batch_index += 1;
        meta_pipeline.pipelines.push(id);
        self.pipelines.push(PipelineBuild {
            source: None,
            operators: Vec::new(),
            sink,
            base_batch_index,
            dependencies: Vec::new(),
            intra_dependencies: Vec::new(),
            preferred_dependencies: Vec::new(),
        });
        id
    }

    /// A child meta pipeline building `sink`'s input; `current` waits for it to complete
    /// (`CreateChildMetaPipeline`).
    fn create_child_meta_pipeline(
        &mut self,
        current: usize,
        meta: usize,
        sink: &PhysicalRef,
        kind: MetaPipelineType,
    ) -> usize {
        let child = self.create_meta_pipeline(Arc::clone(sink), kind, Some(current));
        self.meta_pipelines[meta].children.push(child);
        let base = self.meta_pipelines[child].base();
        self.pipelines[current].dependencies.push(base);
        child
    }

    /// How many threads the pipelines producing `op`'s rows can keep busy
    /// (`EstimatedThreadCount`): the largest leaf decides, and the inputs of a union run
    /// at the same time.
    fn thread_count(&mut self, op: &PhysicalRef) -> u64 {
        let key = operator_key(op);
        if let Some(&count) = self.thread_counts.get(&key) {
            return count;
        }
        let children = op.children().iter().map(|child| self.thread_count(child));
        let count = if op.children().is_empty() {
            (self.estimates.get(op) / (DEFAULT_ROW_GROUP_SIZE * 2)).max(1)
        } else if op.is_union() {
            children.fold(0, u64::saturating_add)
        } else {
            children.fold(0, u64::max)
        };
        self.thread_counts.insert(key, count);
        count
    }

    /// Whether producing `op`'s rows keeps all threads busy (`CanSaturateThreads`).
    fn can_saturate_threads(&mut self, op: &PhysicalRef) -> bool {
        self.threads
            .is_some_and(|threads| self.thread_count(op) >= threads)
    }

    /// Whether the pipeline's source has work for more than all threads
    /// (`PipelineExceedsThreadCount`).
    fn exceeds_thread_count(&mut self, pipeline: usize) -> bool {
        let (Some(threads), Some(source)) = (self.threads, self.pipelines[pipeline].source.clone()) else {
            return false;
        };
        self.thread_count(&source) > threads
    }

    /// The pipelines of the meta pipeline created after `start`.
    fn pipelines_after(&self, meta: usize, start: usize) -> Result<Vec<usize>> {
        let pipelines = &self.meta_pipelines[meta].pipelines;
        let position = pipelines
            .iter()
            .position(|&pipeline| pipeline == start)
            .ok_or_else(|| Error::internal("pipeline not found in its meta pipeline"))?;
        Ok(pipelines[position + 1..].to_vec())
    }

    /// The last meta pipeline created below `meta` (`MetaPipeline::GetLastChild`).
    fn last_child(&self, meta: usize) -> usize {
        let mut last = meta;
        while let Some(&child) = self.meta_pipelines[last].children.last() {
            last = child;
        }
        last
    }

    /// `meta` and its descendants, each child directly followed by its own descendants
    /// (`GetMetaPipelines(recursive = true)`).
    fn meta_pipelines_below(&self, meta: usize, out: &mut Vec<usize>) {
        for &child in &self.meta_pipelines[meta].children {
            out.push(child);
            self.meta_pipelines_below(child, out);
        }
    }

    /// Makes every pipeline of the meta pipelines created below `meta` after
    /// `last_child` wait for `dependencies` (`AddRecursiveDependencies`).
    fn add_recursive_dependencies(
        &mut self,
        meta: usize,
        dependencies: &[usize],
        last_child: usize,
        mode: RecursiveDependencyMode,
    ) {
        let dependencies: Vec<usize> = dependencies
            .iter()
            .copied()
            .filter(|&id| mode == RecursiveDependencyMode::Force || self.exceeds_thread_count(id))
            .collect();
        if dependencies.is_empty() {
            return;
        }
        let mut order = vec![meta];
        self.meta_pipelines_below(meta, &mut order);
        let Some(position) = order.iter().position(|&id| id == last_child) else {
            return;
        };
        for &later in &order[position + 1..] {
            for pipeline in self.meta_pipelines[later].pipelines.clone() {
                if mode == RecursiveDependencyMode::Force {
                    self.pipelines[pipeline]
                        .intra_dependencies
                        .extend_from_slice(&dependencies);
                } else if self.exceeds_thread_count(pipeline) {
                    self.pipelines[pipeline]
                        .preferred_dependencies
                        .extend_from_slice(&dependencies);
                }
            }
        }
    }

    /// Gives `pipeline` its own finish event; the pipelines created after it finish with
    /// it (`MetaPipeline::AddFinishEvent`).
    fn add_finish_event(&mut self, meta: usize, pipeline: usize) {
        let meta_pipeline = &mut self.meta_pipelines[meta];
        debug_assert!(!meta_pipeline.finish_pipelines.contains(&pipeline));
        meta_pipeline.finish_pipelines.push(pipeline);
        let created: Vec<usize> = meta_pipeline
            .pipelines
            .iter()
            .skip_while(|&&p| p != pipeline)
            .skip(1)
            .copied()
            .collect();
        for later in created {
            meta_pipeline.finish_map.insert(later, pipeline);
        }
    }

    /// `MetaPipeline::CreateUnionPipeline`: a pipeline with the operators collected so far
    /// in `current` and the same dependencies.
    fn create_union_pipeline(&mut self, meta: usize, current: usize, order_matters: bool) -> usize {
        let sink = Arc::clone(&self.pipelines[current].sink);
        let union = self.create_pipeline(meta, sink);
        let (operators, dependencies, intra_dependencies, preferred_dependencies) = {
            let current = &self.pipelines[current];
            (
                current.operators.clone(),
                current.dependencies.clone(),
                current.intra_dependencies.clone(),
                current.preferred_dependencies.clone(),
            )
        };
        let pipeline = &mut self.pipelines[union];
        // The batch index is assigned when the branch is built.
        pipeline.base_batch_index = 0;
        pipeline.operators = operators;
        pipeline.dependencies = dependencies;
        pipeline.intra_dependencies = intra_dependencies;
        pipeline.preferred_dependencies = preferred_dependencies;
        if order_matters {
            pipeline.intra_dependencies.push(current);
        }
        union
    }

    /// `MetaPipeline::CreateChildPipeline`: a pipeline into the same sink whose source is
    /// `op` (a join emitting unmatched build rows), with the operators above `op`. It runs
    /// after `current` and everything built since `last_pipeline`.
    fn create_child_pipeline(
        &mut self,
        meta: usize,
        current: usize,
        op: &PhysicalRef,
        last_pipeline: usize,
    ) -> Result<()> {
        let sink = Arc::clone(&self.pipelines[current].sink);
        let child = self.pipelines.len();
        let operators: Vec<PhysicalRef> = self.pipelines[current]
            .operators
            .iter()
            .take_while(|current_op| !Arc::ptr_eq(current_op, op))
            .cloned()
            .collect();
        let mut intra_dependencies = vec![current];
        intra_dependencies.extend(self.pipelines_after(meta, last_pipeline)?);
        self.meta_pipelines[meta].pipelines.push(child);
        self.pipelines.push(PipelineBuild {
            source: Some(Arc::clone(op)),
            operators,
            sink,
            base_batch_index: self.pipelines[current].base_batch_index,
            dependencies: Vec::new(),
            intra_dependencies,
            preferred_dependencies: Vec::new(),
        });
        Ok(())
    }

    fn first_child<'b>(op: &'b PhysicalRef, role: &str) -> Result<&'b PhysicalRef> {
        op.children()
            .first()
            .ok_or_else(|| Error::internal(format!("{role} {} has no input", op.name())))
    }

    /// Adds `op` and its inputs to pipeline `current` of meta pipeline `meta`
    /// (`PhysicalOperator::BuildPipelines` and its overrides).
    fn build_operator(&mut self, op: &PhysicalRef, current: usize, meta: usize) -> Result<()> {
        if op.is_union() {
            return self.build_union(op, current, meta);
        }
        if op.is_cte() {
            // `PhysicalCTE::BuildPipelines`: the definition is materialised by a child
            // meta pipeline, the query continues the current pipeline.
            let [definition, query] = op.children() else {
                return Err(Error::internal("CTE must have two inputs"));
            };
            let key = operator_key(op);
            let mut side_effects = None;
            if let Some(&existing) = self.sink_meta_pipelines.get(&key) {
                let base = self.meta_pipelines[existing].base();
                self.pipelines[current].dependencies.push(base);
            } else {
                let child = self.create_child_meta_pipeline(current, meta, op, MetaPipelineType::Regular);
                let base = self.meta_pipelines[child].base();
                self.build_operator(definition, base, child)?;
                if op.cte_body_has_side_effects() {
                    // Everything the query side builds runs after the data-modifying
                    // definition, as if each read it.
                    side_effects = Some((
                        self.meta_pipelines[child].pipelines.clone(),
                        self.last_child(meta),
                    ));
                }
            }
            self.build_operator(query, current, meta)?;
            if let Some((pipelines, last_child)) = side_effects {
                self.add_recursive_dependencies(meta, &pipelines, last_child, RecursiveDependencyMode::Force);
            }
            return Ok(());
        }
        if op.as_sink().is_some() && op.as_operator().is_some() {
            return self.build_join(op, current, meta);
        }
        if op.as_sink().is_some() && op.sinks_all_children() {
            // `PhysicalIEJoin::BuildPipelines`: one child meta pipeline sinks both inputs,
            // the right one first. The sink is finalized after the right pipeline and again
            // after the left one, which runs after the first finalize.
            self.pipelines[current].source = Some(Arc::clone(op));
            let child = self.create_child_meta_pipeline(current, meta, op, MetaPipelineType::Regular);
            let [left, right] = op.children() else {
                return Err(Error::internal(format!("{} must have two inputs", op.name())));
            };
            let right_pipeline = self.meta_pipelines[child].base();
            self.build_operator(right, right_pipeline, child)?;
            let left_pipeline = self.create_pipeline(child, Arc::clone(op));
            self.build_operator(left, left_pipeline, child)?;
            // Despite having the same sink, the left pipeline and everything created after
            // it get their own finish event: the sink is finalized twice.
            self.add_finish_event(child, left_pipeline);
            return Ok(());
        }
        if op.as_sink().is_some() {
            // A sink ends a child pipeline and is the source of the current one.
            self.pipelines[current].source = Some(Arc::clone(op));
            let child = self.create_child_meta_pipeline(current, meta, op, MetaPipelineType::Regular);
            let base = self.meta_pipelines[child].base();
            return self.build_operator(Self::first_child(op, "sink")?, base, child);
        }
        if op.as_operator().is_some() {
            self.pipelines[current].operators.push(Arc::clone(op));
            return self.build_operator(Self::first_child(op, "operator")?, current, meta);
        }
        if op.as_source().is_some() {
            self.pipelines[current].source = Some(Arc::clone(op));
            // Scans of data materialised elsewhere in the plan (delim and CTE scans) wait
            // for the sink producing it (`PhysicalColumnDataScan::BuildPipelines`); a sink
            // not built yet is built as a child meta pipeline here.
            for dependency in op.source_dependencies() {
                let key = operator_key(&dependency);
                if let Some(&existing) = self.sink_meta_pipelines.get(&key) {
                    let base = self.meta_pipelines[existing].base();
                    self.pipelines[current].dependencies.push(base);
                    continue;
                }
                let child =
                    self.create_child_meta_pipeline(current, meta, &dependency, MetaPipelineType::Regular);
                let base = self.meta_pipelines[child].base();
                self.build_operator(Self::first_child(&dependency, "sink")?, base, child)?;
            }
            return Ok(());
        }
        Err(Error::internal(format!(
            "operator {} has no pipeline role",
            op.name()
        )))
    }

    /// `PhysicalJoin::BuildJoinPipelines`: the join probes in the current pipeline, its
    /// right input is built by a child meta pipeline, and a join that is also a source
    /// (outer joins emitting unmatched build rows) gets a pipeline that runs after the
    /// probe with the operators above it. A build side that keeps all threads busy runs
    /// before everything the left input is computed from, so that large joins below each
    /// other do not all hold their data at once.
    fn build_join(&mut self, op: &PhysicalRef, current: usize, meta: usize) -> Result<()> {
        let [left, right] = op.children() else {
            return Err(Error::internal(format!(
                "join {} must have two inputs",
                op.name()
            )));
        };
        self.pipelines[current].operators.push(Arc::clone(op));
        let last_pipeline = *self.meta_pipelines[meta]
            .pipelines
            .last()
            .ok_or_else(|| Error::internal("meta pipeline without pipelines"))?;
        let child = self.create_child_meta_pipeline(current, meta, op, MetaPipelineType::JoinBuild);
        let base = self.meta_pipelines[child].base();
        self.build_operator(right, base, child)?;
        let large_build = self.can_saturate_threads(right).then(|| {
            (
                self.meta_pipelines[child].pipelines.clone(),
                self.last_child(meta),
            )
        });
        self.build_operator(left, current, meta)?;
        if let Some((pipelines, last_child)) = large_build {
            self.add_recursive_dependencies(
                meta,
                &pipelines,
                last_child,
                RecursiveDependencyMode::RespectParallelism,
            );
        }
        if op.as_source().is_some() {
            self.create_child_pipeline(meta, current, op, last_pipeline)?;
        }
        Ok(())
    }

    /// `PhysicalUnion::BuildPipelines`: every branch after the first runs in a union
    /// pipeline with the operators collected so far; if the order of the rows matters,
    /// each branch waits for the branches before it. Branches also run one after another
    /// once one that collects its data keeps all threads busy.
    fn build_union(&mut self, op: &PhysicalRef, current: usize, meta: usize) -> Result<()> {
        let children = op.children();
        let union = op
            .as_ref()
            .as_any()
            .downcast_ref::<PhysicalUnion>()
            .ok_or_else(|| Error::internal("UNION is not a physical union"))?;
        if children.is_empty() {
            return Err(Error::internal("UNION must have inputs"));
        }
        let ordered = !union.allow_out_of_order();
        let sink = Arc::clone(&self.pipelines[current].sink);
        let order_matters = ordered
            || is_order_dependent(
                self.pipelines[current].source.as_ref(),
                &self.pipelines[current].operators,
                Some(&sink),
                self.preserve_insertion_order,
            )
            || (self.preserve_insertion_order && sink.sink_order_dependent())
            || sink.required_partition_info().batch_index
            || !sink.parallel_sink();
        let union_pipelines: Vec<usize> = (1..children.len())
            .map(|_| self.create_union_pipeline(meta, current, order_matters))
            .collect();
        self.build_operator(&children[0], current, meta)?;
        let mut large_branch = false;
        for (i, child) in children.iter().enumerate().skip(1) {
            let union = union_pipelines[children.len() - i - 1];
            let previous = &children[i - 1];
            large_branch |= contains_sink(previous) && self.can_saturate_threads(previous);
            let mut earlier = None;
            if order_matters || large_branch {
                // The branch comes after all pipelines created by the branches before it.
                let mut created = self.pipelines_after(meta, union)?;
                let pipeline = &mut self.pipelines[union];
                if order_matters {
                    pipeline.intra_dependencies.extend_from_slice(&created);
                } else {
                    pipeline.preferred_dependencies.extend_from_slice(&created);
                }
                if ordered {
                    // The union pipeline waits for `current` already; what its branch is
                    // computed from has to as well.
                    created.push(current);
                }
                if ordered || large_branch {
                    earlier = Some((created, self.last_child(meta)));
                }
            }
            // `AssignNextBatchIndex`.
            let meta_pipeline = &mut self.meta_pipelines[meta];
            self.pipelines[union].base_batch_index = meta_pipeline.next_batch_index * BATCH_INCREMENT;
            meta_pipeline.next_batch_index += 1;
            self.build_operator(child, union, meta)?;
            if let Some((created, last_child)) = earlier {
                let mode = if ordered {
                    RecursiveDependencyMode::Force
                } else {
                    RecursiveDependencyMode::RespectParallelism
                };
                self.add_recursive_dependencies(meta, &created, last_child, mode);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::CardinalityEstimates;
    use crate::operators::{CollectorKind, PhysicalCrossProduct, PhysicalDummyScan, PhysicalResultCollector};

    fn scan() -> PhysicalRef {
        Arc::new(PhysicalDummyScan::new(Vec::new()))
    }

    fn cross(left: PhysicalRef, right: PhysicalRef) -> PhysicalRef {
        Arc::new(PhysicalCrossProduct::new(Vec::new(), left, right))
    }

    /// The pipelines of `plan`, whose scans all read `rows` rows, with 4 threads.
    fn graph(plan: PhysicalRef, rows: u64) -> PipelineGraph {
        fn scans(op: &PhysicalRef, rows: u64, out: &mut Vec<(usize, u64)>) {
            if op.children().is_empty() {
                out.push((operator_key(op), rows));
            }
            for child in op.children() {
                scans(child, rows, out);
            }
        }
        let mut estimates = Vec::new();
        scans(&plan, rows, &mut estimates);
        let estimates: CardinalityEstimates = estimates.into_iter().collect();
        let collector = CollectorKind::Materialized { parallel: true };
        let root: PhysicalRef = Arc::new(PhysicalResultCollector::with_kind(plan, collector));
        PipelineBuilder::build(&root, false, &estimates, u64::MAX, Some(4)).unwrap()
    }

    #[test]
    fn a_large_build_side_runs_before_the_builds_of_the_other_side() {
        let plan = || cross(cross(scan(), scan()), scan());
        // Pipeline 1 builds the outer join and pipeline 2 the inner one.
        assert_eq!(graph(plan(), 10_000_000).preferred_order, [(2, 1)]);
        assert_eq!(graph(plan(), 100_000).preferred_order, []);
    }

    #[test]
    fn large_branches_of_a_union_run_one_after_another() {
        let plan = |allow_out_of_order| -> PhysicalRef {
            let branches = (0..3).map(|_| cross(scan(), scan())).collect();
            Arc::new(PhysicalUnion::new(Vec::new(), branches, allow_out_of_order))
        };
        // Pipelines 0, 2 and 1 are the branches, and 3, 4 and 5 build their joins.
        assert_eq!(graph(plan(true), 10_000_000).preferred_order, [(1, 2), (5, 2)]);
        assert_eq!(graph(plan(true), 100_000).preferred_order, []);

        let ordered = graph(plan(false), 100_000);
        assert_eq!(ordered.preferred_order, []);
        let waits_for = |id: usize| ordered.pipelines[id].intra_dependencies.clone();
        assert_eq!((waits_for(4), waits_for(5)), (vec![0], vec![2, 0]));
        assert!(waits_for(2).contains(&0) && waits_for(1).contains(&2));
    }
}
