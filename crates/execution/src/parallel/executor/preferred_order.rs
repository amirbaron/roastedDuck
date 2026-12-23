//! Adds the order that saves memory (`PipelineGraph::preferred_order`) to the event
//! graph, as far as the rest of the graph allows it. DuckDB does this in
//! `PipelineBuildState`, where it removes the optional dependencies that would keep the
//! reader of a streaming CTE from draining its producer.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use super::{Event, PipelineEventStack, PipelineGraph};

fn key(event: &Arc<Event>) -> usize {
    Arc::as_ptr(event).addr()
}

/// What has to happen before what. Nodes are numbered from 0.
#[derive(Default)]
struct Order {
    /// The nodes waiting for a node, and whether they have to.
    waiting: Vec<Vec<(usize, bool)>>,
    required: Vec<usize>,
    preferred: Vec<usize>,
}

impl Order {
    fn new(nodes: usize) -> Self {
        Self {
            waiting: vec![Vec::new(); nodes],
            required: vec![0; nodes],
            preferred: vec![0; nodes],
        }
    }

    fn add_node(&mut self) -> usize {
        self.waiting.push(Vec::new());
        self.required.push(0);
        self.preferred.push(0);
        self.waiting.len() - 1
    }

    fn require(&mut self, before: usize, after: usize) {
        self.waiting[before].push((after, true));
        self.required[after] += 1;
    }

    fn prefer(&mut self, before: usize, after: usize) {
        self.waiting[before].push((after, false));
        self.preferred[after] += 1;
    }

    /// The position of every node in an order that has everything required and, where
    /// only a preference is in the way, goes on without it. `None` if the requirements
    /// contradict each other.
    fn positions(mut self) -> Option<Vec<usize>> {
        let nodes = self.waiting.len();
        let mut positions = vec![usize::MAX; nodes];
        let mut ready = VecDeque::new();
        let mut held_back = VecDeque::new();
        for node in 0..nodes {
            if self.required[node] == 0 {
                let queue = if self.preferred[node] == 0 {
                    &mut ready
                } else {
                    &mut held_back
                };
                queue.push_back(node);
            }
        }
        let mut position = 0;
        while let Some(node) = ready.pop_front().or_else(|| held_back.pop_front()) {
            if positions[node] != usize::MAX {
                // It was held back until its last preference was met.
                continue;
            }
            positions[node] = position;
            position += 1;
            for (after, required) in std::mem::take(&mut self.waiting[node]) {
                let count = if required {
                    &mut self.required
                } else {
                    &mut self.preferred
                };
                count[after] -= 1;
                if positions[after] == usize::MAX && self.required[after] == 0 {
                    if self.preferred[after] == 0 {
                        ready.push_back(after);
                    } else if required {
                        held_back.push_back(after);
                    }
                }
            }
        }
        (position == nodes).then_some(positions)
    }
}

/// Makes pipelines wait for the ones preferred before them.
pub(super) fn schedule(
    graph: &PipelineGraph,
    events: &[Arc<Event>],
    stacks: &HashMap<usize, PipelineEventStack>,
) {
    let execute = |pipeline: usize| stacks.get(&pipeline).map(|stack| &stack.pipeline);
    let preferred: Vec<_> = graph
        .preferred_order
        .iter()
        // The producer of a CTE does the work of a pipeline it pushes into.
        .filter(|&&(pipeline, _)| !graph.pipelines[pipeline].external_input)
        .filter_map(|&(pipeline, earlier)| Some((execute(pipeline)?, execute(earlier)?)))
        .collect();
    if preferred.is_empty() {
        return;
    }
    let nodes: HashMap<usize, usize> = events
        .iter()
        .enumerate()
        .map(|(node, event)| (key(event), node))
        .collect();
    let mut order = Order::new(events.len());

    // A blocked producer goes on once a reader drains the exchange. The reader has to
    // start before the producer is done, so its start is a node of its own.
    let mut producers = HashMap::<usize, Vec<usize>>::new();
    for (id, pipeline) in graph.pipelines.iter().enumerate() {
        if let (Some(exchange), Some(event)) = (&pipeline.buffered_output, execute(id)) {
            producers
                .entry(Arc::as_ptr(exchange).addr())
                .or_default()
                .push(nodes[&key(event)]);
        }
    }
    let mut starts = HashMap::new();
    for (id, pipeline) in graph.pipelines.iter().enumerate() {
        if let (Some((exchange, _)), Some(event)) = (&pipeline.buffered_input, execute(id)) {
            let (start, end) = (order.add_node(), nodes[&key(event)]);
            starts.insert(end, start);
            order.require(start, end);
            for &producer in producers.get(&Arc::as_ptr(exchange).addr()).into_iter().flatten() {
                order.require(start, producer);
                order.require(producer, end);
            }
        }
    }
    let start = |node: usize| starts.get(&node).copied().unwrap_or(node);

    for (before, event) in events.iter().enumerate() {
        for after in event.parents() {
            if let Some(&after) = nodes.get(&key(&after)) {
                order.require(before, start(after));
            }
        }
    }
    for (pipeline, earlier) in &preferred {
        order.prefer(nodes[&key(earlier)], start(nodes[&key(pipeline)]));
    }
    let Some(positions) = order.positions() else {
        return;
    };
    for (pipeline, earlier) in preferred {
        if positions[nodes[&key(earlier)]] < positions[start(nodes[&key(pipeline)])] {
            pipeline.add_dependency(earlier);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Order;

    #[test]
    fn preferences_are_met_unless_a_requirement_is_in_the_way() {
        let mut order = Order::new(4);
        order.require(0, 1);
        order.prefer(2, 1);
        order.prefer(3, 2);
        let positions = order.positions().unwrap();
        assert!(positions[0] < positions[1] && positions[2] < positions[1]);
        assert!(positions[3] < positions[2]);

        // 1 has to come after 0, so 0 cannot wait for 1. The other preference stays.
        let mut order = Order::new(3);
        order.require(0, 1);
        order.prefer(1, 0);
        order.prefer(2, 1);
        let positions = order.positions().unwrap();
        assert!(positions[0] < positions[1] && positions[2] < positions[1]);
    }

    #[test]
    fn contradicting_requirements_have_no_order() {
        let mut order = Order::new(2);
        order.require(0, 1);
        order.require(1, 0);
        assert!(order.positions().is_none());
    }
}
