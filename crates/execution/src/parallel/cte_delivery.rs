//! Decide how each CTE scan receives rows after the complete dependency
//! graph is available. Synchronous pushes and bounded exchanges can coexist
//! with readers that require a materialized collection.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use roastedduck_common::{Error, Result};

use super::cte_exchange::CteExchange;
use super::meta_pipeline::{MetaPipeline, MetaPipelineType, operator_key};
use super::pipeline::Pipeline;
use crate::CardinalityEstimates;
use crate::operator::PhysicalRef;
use crate::operators::{PhysicalCte, PhysicalCteScan, PhysicalHashJoin};

fn hash_join(op: &PhysicalRef) -> bool {
    op.as_ref().as_any().is::<PhysicalHashJoin>()
}

fn hash_consumer(p: &Pipeline) -> bool {
    hash_join(&p.sink) || p.operators.iter().any(hash_join)
}

fn build_barriers(pipelines: &[Arc<Pipeline>], metas: &[MetaPipeline]) -> HashSet<usize> {
    // Sibling hash builds synchronize their finalization. Do not move
    // one build ahead of a CTE while its sibling could wait on the CTE.
    let mut barriers = HashSet::new();
    for meta in metas {
        let joins: Vec<_> = meta
            .children
            .iter()
            .filter(|&&i| metas[i].kind == MetaPipelineType::JoinBuild)
            .collect();
        if joins.len() > 1
            && joins.iter().any(|&&i| {
                let build = &metas[i];
                build.pipelines.len() != 1 || !pipelines[build.base()].dependencies.is_empty()
            })
        {
            barriers.extend(joins.into_iter().map(|&i| metas[i].base()));
        }
    }

    barriers
}

/// Hash joins may need the build and probe sides in separate phases.
/// Retain small shared inputs and stream larger ones under memory pressure.
fn streaming_hash_inputs(
    pipelines: &[Arc<Pipeline>],
    inputs: &HashMap<usize, usize>,
    estimates: &CardinalityEstimates,
    operator_limit: u64,
) -> HashSet<usize> {
    // Estimate each input before rejecting cyclic edges. A self join
    // can feed its build directly while retaining rows for the probe.
    let mut candidates = HashMap::<usize, usize>::new();
    let mut hash_inputs = HashSet::new();
    for pipeline in pipelines {
        if !pipeline.source.as_ref().as_any().is::<PhysicalCteScan>() {
            continue;
        }
        let deps = pipeline.source.source_dependencies();
        let [sink] = deps.as_slice() else { continue };
        let Some(cte) = sink.as_ref().as_any().downcast_ref::<PhysicalCte>() else {
            continue;
        };
        if pipeline.can_use_external_input() || pipeline.can_buffer_cte(cte.consumer_count() == 1) {
            let key = operator_key(sink);
            *candidates.entry(key).or_default() += 1;
            if hash_consumer(pipeline) {
                hash_inputs.insert(key);
            }
        }
    }
    let mut streaming = HashSet::new();
    let mut sizes = Vec::new();
    for (index, pipeline) in pipelines.iter().enumerate() {
        let key = operator_key(&pipeline.sink);
        if !hash_inputs.contains(&key) || inputs[&key] != 1 {
            continue;
        }
        let Some(cte) = pipeline.sink.as_ref().as_any().downcast_ref::<PhysicalCte>() else {
            continue;
        };
        if candidates[&key] < cte.consumer_count() {
            continue;
        }
        if cte.consumer_count() == 1 {
            streaming.insert(index);
            continue;
        }
        let definition = &pipeline.sink.children()[0];
        let width = definition
            .types()
            .iter()
            .map(|ty| ty.physical_type().size().max(1) as u64)
            .fold(0_u64, u64::saturating_add);
        sizes.push((estimates.get(definition).saturating_mul(width), index));
    }
    // Spend at most half the operator budget on materializing hash
    // inputs. Subtracting from the remaining budget cannot wrap when
    // several estimates independently saturate.
    sizes.sort_unstable();
    let mut budget = operator_limit / 2;
    for (size, index) in sizes {
        if size > budget {
            streaming.insert(index);
        } else {
            budget -= size;
        }
    }

    streaming
}

pub(super) fn select_cte_consumers(
    pipelines: &mut [Arc<Pipeline>],
    metas: &[MetaPipeline],
    estimates: &CardinalityEstimates,
    operator_limit: u64,
) -> Result<()> {
    if !pipelines.iter().any(|pipeline| pipeline.sink.is_cte()) {
        return Ok(());
    }
    let barriers = build_barriers(pipelines, metas);
    let mut inputs = HashMap::new();
    for pipeline in pipelines.iter() {
        *inputs.entry(operator_key(&pipeline.sink)).or_insert(0_usize) += 1;
    }

    let streaming = streaming_hash_inputs(pipelines, &inputs, estimates, operator_limit);
    let mut selected: HashMap<usize, Vec<usize>> = HashMap::new();
    for (i, pipeline) in pipelines.iter().enumerate() {
        if pipeline.sink.is_cte() {
            selected.entry(i).or_default();
        }
        if !pipeline.source.as_ref().as_any().is::<PhysicalCteScan>() {
            continue;
        }
        let deps = pipeline.source.source_dependencies();
        let [sink] = deps.as_slice() else { continue };
        let Some(&producer) = pipeline
            .dependencies
            .iter()
            .find(|&&i| Arc::ptr_eq(sink, &pipelines[i].sink))
        else {
            continue;
        };
        if !sink.is_cte() || sink.cte_body_has_side_effects() || inputs[&operator_key(sink)] != 1 {
            continue;
        }
        let probe = pipeline.operators.iter().any(hash_join);
        if hash_consumer(pipeline) && (!streaming.contains(&producer) || !pipeline.can_use_external_input()) {
            continue;
        }
        // Probes of independent UNION ALL arms may share a parallel
        // aggregate sink. The hash-join source pipelines that emit
        // unmatched rows or spilled partitions still run after the probes.
        if inputs[&operator_key(&pipeline.sink)] != 1 {
            let compatible = probe
                && !hash_join(&pipeline.sink)
                && pipelines
                    .iter()
                    .filter(|p| Arc::ptr_eq(&p.sink, &pipeline.sink))
                    .all(|p| {
                        (hash_join(&p.source) && !p.intra_dependencies.is_empty())
                            || (p.source.as_ref().as_any().is::<PhysicalCteScan>()
                                && p.dependencies.contains(&producer)
                                && p.can_use_external_input())
                    });
            if !compatible {
                continue;
            }
        }
        // A probe can be pushed only after its independent build side
        // has finished. Restrict added edges to leaf builds.
        if pipeline
            .dependencies
            .iter()
            .filter(|&&dep| dep != producer)
            .any(|&dep| {
                let build = &pipelines[dep];
                !probe
                    || barriers.contains(&dep)
                    || !hash_join(&build.sink)
                    || !pipeline
                        .operators
                        .iter()
                        .any(|join| Arc::ptr_eq(join, &build.sink))
                    || !build.dependencies.is_empty()
                    || !build.intra_dependencies.is_empty()
                    || inputs[&operator_key(&build.sink)] != 1
            })
        {
            continue;
        }
        selected.entry(producer).or_default().push(i);
    }
    for (producer, consumers) in selected {
        attach_consumers(pipelines, producer, consumers)?;
    }
    Ok(())
}

fn attach_consumers(pipelines: &mut [Arc<Pipeline>], producer: usize, consumers: Vec<usize>) -> Result<()> {
    let count = pipelines[producer]
        .sink
        .as_ref()
        .as_any()
        .downcast_ref::<PhysicalCte>()
        .ok_or_else(|| Error::internal("Missing CTE producer"))?
        .consumer_count();
    let mut direct = Vec::new();
    let mut prerequisites = Vec::new();
    let mut buffered = Vec::new();
    for index in consumers {
        let consumer = Arc::get_mut(&mut pipelines[index])
            .ok_or_else(|| Error::internal("CTE consumer pipeline already shared"))?;
        if consumer.can_use_external_input() {
            consumer.external_input = true;
            prerequisites.extend(
                consumer
                    .dependencies
                    .iter()
                    .copied()
                    .filter(|&dep| dep != producer),
            );
            direct.push(Arc::clone(&pipelines[index]));
        } else if consumer.can_buffer_cte(count == 1) {
            // Its own task reads the exchange, without waiting for
            // the completed CTE. Other readers keep their edges.
            consumer.dependencies.clear();
            buffered.push(index);
        }
    }
    let exchange = if buffered.is_empty() {
        None
    } else {
        let exchange = Arc::new(CteExchange::new(buffered.len()));
        for (slot, &index) in buffered.iter().enumerate() {
            let consumer = Arc::get_mut(&mut pipelines[index])
                .ok_or_else(|| Error::internal("Buffered consumer already shared"))?;
            consumer.buffered_input = Some((Arc::clone(&exchange), slot));
        }
        Some(exchange)
    };
    let producer = Arc::get_mut(&mut pipelines[producer])
        .ok_or_else(|| Error::internal("CTE producer pipeline already shared"))?;
    producer.dependencies.extend(prerequisites);
    producer.materialized_consumers = count
        .checked_sub(direct.len() + buffered.len())
        .ok_or_else(|| Error::internal("Too many CTE consumers"))?;
    producer.direct_consumers = direct;
    producer.buffered_output = exchange;

    Ok(())
}
