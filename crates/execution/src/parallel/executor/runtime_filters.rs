//! Schedule small join builds before the scans that consume their filters
//! (DuckDB's `runtime_filter_schedule.cpp`). The dependency test also
//! includes waits that do not appear in the executor's event graph.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use super::operator_key;
use super::{CardinalityEstimates, Event, MetaPipelineType, PipelineEventStack, PipelineGraph};

fn key(event: &Arc<Event>) -> usize {
    Arc::as_ptr(event).addr()
}

#[derive(Default)]
struct Dependencies(HashMap<usize, Vec<usize>>);

impl Dependencies {
    fn closure(&self, mut pending: Vec<usize>) -> HashSet<usize> {
        let mut result = HashSet::new();
        while let Some(id) = pending.pop() {
            if result.insert(id)
                && let Some(next) = self.0.get(&id)
            {
                pending.extend_from_slice(next);
            }
        }
        result
    }

    fn add(&mut self, before: usize, after: usize) {
        self.0.entry(after).or_default().push(before);
    }
}

pub(super) fn schedule(
    graph: &PipelineGraph,
    events: &[Arc<Event>],
    stacks: &HashMap<usize, PipelineEventStack>,
    estimates: &CardinalityEstimates,
) {
    let mut publications = Vec::new();
    let mut join_builds = Vec::new();
    for meta in &graph.meta_pipelines {
        let id = meta.base();
        // Reused recursive builds have no events. Their published
        // filters still describe the same immutable build table.
        let Some(stack) = stacks.get(&id) else { continue };
        let complete = &stack.complete;
        if meta.kind == MetaPipelineType::JoinBuild {
            join_builds.push(key(complete));
        }
        let sink = &graph.pipelines[id].sink;
        if !sink.join_filters().is_empty() {
            // Even a build that cannot be scheduled first must clear the
            // previous execution before a scan can take its snapshot.
            let build = estimates.get(&sink.children()[1]);
            let probe = estimates.get(&sink.children()[0]);
            for target in sink.join_filters().iter().flat_map(|filter| &filter.targets) {
                target.dynamic_filters.clear_filters(operator_key(sink));
                if build < probe.max(target.estimated_scan_cardinality) {
                    publications.push((complete, Arc::as_ptr(&target.dynamic_filters).addr()));
                }
            }
        }
    }
    if publications.is_empty() {
        return;
    }
    let mut dependencies = Dependencies::default();
    for event in events {
        for parent in event.parents() {
            dependencies.add(key(event), key(&parent));
        }
    }
    let builds = dependencies.closure(join_builds);
    let mut sources = HashMap::<usize, Vec<&Arc<Event>>>::new();
    let mut streams = HashMap::<usize, usize>::new();
    for (index, pipeline) in graph.pipelines.iter().enumerate() {
        let Some(stack) = stacks.get(&index) else { continue };
        let execute = &stack.pipeline;
        // A blocked producer needs a reader to drain the exchange, and the
        // reader can wait for the producer to supply a batch or finish.
        for exchange in pipeline
            .buffered_output
            .iter()
            .chain(pipeline.buffered_input.iter().map(|(input, _)| input))
        {
            if let Some(other) = streams.insert(Arc::as_ptr(exchange).addr(), key(execute)) {
                dependencies.add(other, key(execute));
                dependencies.add(key(execute), other);
            }
        }
        let Some(filters) = pipeline.source.dynamic_filters() else {
            continue;
        };
        if !builds.contains(&key(execute))
            && pipeline
                .source
                .table_filters()
                .is_none_or(roastedduck_storage::TableFilterSet::is_empty)
        {
            sources
                .entry(std::ptr::from_ref(filters).addr())
                .or_default()
                .push(execute);
        }
        for alternative in filters.disjunction_filters() {
            sources
                .entry(Arc::as_ptr(&alternative).addr())
                .or_default()
                .push(execute);
        }
    }
    for (complete, target) in publications {
        let Some(scans) = sources.get(&target) else {
            continue;
        };
        for &execute in scans {
            let id = key(execute);
            if dependencies
                .0
                .get(&id)
                .is_some_and(|deps| deps.contains(&key(complete)))
            {
                continue;
            }
            if !dependencies.closure(vec![key(complete)]).contains(&id) {
                execute.add_dependency(complete);
                dependencies.add(key(complete), id);
            }
        }
    }
}
