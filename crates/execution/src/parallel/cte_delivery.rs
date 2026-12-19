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

fn build_barriers(
    pipelines: &[Arc<Pipeline>],
    metas: &[MetaPipeline],
    estimates: &CardinalityEstimates,
) -> HashSet<usize> {
    // Mirror the schedule's one-way sibling barriers. Do not move a
    // coordinating build ahead of a CTE while a sibling could wait on it.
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
            barriers.extend(
                joins
                    .into_iter()
                    .filter(|&&i| metas[i].coordinates_build(pipelines, estimates))
                    .map(|&i| metas[i].base()),
            );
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

#[derive(Clone, Copy, Debug)]
pub(super) enum Reason {
    Cost,
    Cycle,
    Gated,
}

/// Check the remaining prerequisites of a consumer before replacing its
/// materialized scan. In particular a join build can itself use this CTE,
/// possibly through another CTE. Pushing into that probe or waiting on its
/// full buffer would prevent the producer from completing.
fn gated_by_producer(pipelines: &[Arc<Pipeline>], consumer: &Pipeline, producer: usize) -> bool {
    let mut pending: Vec<_> = consumer
        .dependencies
        .iter()
        .copied()
        .filter(|&i| i != producer)
        .collect();
    pending.extend_from_slice(&consumer.intra_dependencies);
    let mut seen = HashSet::new();
    while let Some(index) = pending.pop() {
        if index == producer {
            return true;
        }
        if seen.insert(index) {
            pending.extend_from_slice(&pipelines[index].dependencies);
            pending.extend_from_slice(&pipelines[index].intra_dependencies);
        }
    }
    false
}

/// A parallel LIMIT explicitly permits unordered input. When two such
/// UNION arms read the same broadcast, gating the second on the first can
/// stall both readers. Retain all required order and batch dependencies.
fn release_unordered_siblings(pipelines: &mut [Arc<Pipeline>]) -> Result<()> {
    for index in 0..pipelines.len() {
        let p = &pipelines[index];
        if p.intra_dependencies.is_empty()
            || !p.source.as_ref().as_any().is::<PhysicalCteScan>()
            || !p.can_stop_source_early()
            || !p.sink.parallel_sink()
            || p.sink.sink_order_dependent()
            || p.sink.required_partition_info().any_required()
            || !p.operators.iter().all(|op| op.parallel_operator())
        {
            continue;
        }
        let deps = p.source.source_dependencies();
        let [cte] = deps.as_slice() else { continue };
        if !p.intra_dependencies.iter().all(|&sibling| {
            let other = &pipelines[sibling];
            Arc::ptr_eq(&p.sink, &other.sink)
                && other.can_stop_source_early()
                && other.operators.iter().all(|op| op.parallel_operator())
                && other
                    .source
                    .source_dependencies()
                    .iter()
                    .any(|source| Arc::ptr_eq(source, cte))
        }) {
            continue;
        }
        Arc::get_mut(&mut pipelines[index])
            .ok_or_else(|| Error::internal("CTE pipeline already shared"))?
            .intra_dependencies
            .clear();
    }
    Ok(())
}

pub(super) fn log_consumers(ctx: &crate::ExecutionContext, pipelines: &[Arc<Pipeline>]) -> Result<()> {
    if ctx.client.logger.is_none() {
        return Ok(());
    }
    for pipeline in pipelines {
        let Some(scan) = pipeline
            .source
            .as_ref()
            .as_any()
            .downcast_ref::<PhysicalCteScan>()
        else {
            continue;
        };
        let deps = pipeline.source.source_dependencies();
        let [cte] = deps.as_slice() else { continue };
        let Some(logger) = ctx.operator_logger(cte.as_ref()) else {
            continue;
        };
        let mode = if pipeline.external_input {
            "DIRECT"
        } else if pipeline.buffered_input.is_some() {
            "BUFFERED"
        } else {
            "MATERIALIZED"
        };
        let mut info = vec![
            ("consumer", scan.consumer_index.to_string()),
            ("mode", mode.to_owned()),
        ];
        if let Some(reason) = pipeline.cte_materialization {
            let reason = match reason {
                Reason::Cost => "COST",
                Reason::Cycle => "CYCLE",
                Reason::Gated => "GATED",
            };
            info.push(("reason", reason.to_owned()));
        }
        logger.log("PhysicalCTE", "SelectConsumer", &info)?;
    }
    Ok(())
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
    release_unordered_siblings(pipelines)?;
    let barriers = build_barriers(pipelines, metas, estimates);
    let mut inputs = HashMap::new();
    for pipeline in pipelines.iter() {
        *inputs.entry(operator_key(&pipeline.sink)).or_insert(0_usize) += 1;
    }

    let streaming = streaming_hash_inputs(pipelines, &inputs, estimates, operator_limit);
    let mut definitions = HashMap::<usize, Vec<usize>>::new();
    for (i, pipeline) in pipelines.iter().enumerate() {
        if pipeline.sink.is_cte() {
            definitions
                .entry(operator_key(&pipeline.sink))
                .or_default()
                .push(i);
        }
    }
    let mut retained = Vec::new();
    let mut transitive = Vec::new();
    let mut selected: HashMap<usize, Vec<usize>> = HashMap::new();
    for (i, pipeline) in pipelines.iter().enumerate() {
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
        if !sink.is_cte() || sink.cte_body_has_side_effects() {
            continue;
        }
        let producers = &definitions[&operator_key(sink)];
        if producers.len() > 1 {
            // Only UNION arms in source order may share this exchange.
            // Unmatched build rows and spill pipelines require their own
            // finalization phases and cannot be interleaved here.
            if !sink.sink_order_dependent()
                || producers[0] != producer
                || producers.iter().skip(1).any(|&id| {
                    pipelines[id].base_batch_index == 0 || pipelines[id].intra_dependencies.is_empty()
                })
            {
                continue;
            }
        }
        let probe = pipeline.operators.iter().any(hash_join);
        let direct = pipeline.can_use_external_input();
        if hash_consumer(pipeline) && direct && !streaming.contains(&producer) {
            retained.push((i, Reason::Cost));
            continue;
        }
        if (direct || pipeline.can_stop_source_early()) && gated_by_producer(pipelines, pipeline, producer) {
            retained.push((i, if direct { Reason::Cycle } else { Reason::Gated }));
            continue;
        }
        let buffered_probe = probe && !direct && pipeline.can_buffer_cte(false);
        if hash_consumer(pipeline) && !direct && !buffered_probe {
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
            let independent_reader = pipeline.can_buffer_cte(false)
                && pipeline.sink.parallel_sink()
                && !pipeline.sink.sink_order_dependent()
                && !pipeline.sink.required_partition_info().any_required();
            if !compatible && !independent_reader {
                continue;
            }
        }
        // A nested CTE leaves the outer definition's completion edge on
        // the final consumer as well as on the producer that actually reads
        // it. Copying it back onto that producer would block a buffered
        // exchange until after its input finishes, preventing it from draining.
        let parent = &pipelines[producer];
        let inherited = if producers.len() == 1
            && pipeline.can_push_batches()
            && parent.sink.required_partition_info().batch_index
            && parent.source.as_ref().as_any().is::<PhysicalCteScan>()
        {
            let upstream = parent.source.source_dependencies();
            parent.dependencies.iter().copied().find(|&dep| {
                let definition = &pipelines[dep].sink;
                definition.is_cte()
                    && !definition.cte_body_has_side_effects()
                    && upstream.iter().any(|op| Arc::ptr_eq(op, definition))
            })
        } else {
            None
        };
        // A probe can be pushed only after its independent build side
        // has finished. Restrict added edges to leaf builds.
        if pipeline
            .dependencies
            .iter()
            .filter(|&&dep| dep != producer && Some(dep) != inherited)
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
        if let Some(dep) = inherited {
            transitive.push((i, dep));
        }
        selected.entry(producer).or_default().push(i);
    }
    for (consumer, dep) in transitive {
        Arc::get_mut(&mut pipelines[consumer])
            .ok_or_else(|| Error::internal("CTE consumer pipeline already shared"))?
            .dependencies
            .retain(|&id| id != dep);
    }
    for (index, reason) in retained {
        Arc::get_mut(&mut pipelines[index])
            .ok_or_else(|| Error::internal("CTE pipeline already shared"))?
            .cte_materialization = Some(reason);
    }
    for producers in definitions.values() {
        let consumers = selected.remove(&producers[0]).unwrap_or_default();
        attach_consumers(pipelines, producers, consumers)?;
    }
    Ok(())
}

fn attach_consumers(
    pipelines: &mut [Arc<Pipeline>],
    producers: &[usize],
    consumers: Vec<usize>,
) -> Result<()> {
    let producer = producers[0];
    let ordered = pipelines[producer].sink.required_partition_info().batch_index;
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
    let mut preferred = None;
    for index in consumers {
        let consumer = Arc::get_mut(&mut pipelines[index])
            .ok_or_else(|| Error::internal("CTE consumer pipeline already shared"))?;
        if producers.len() == 1
            && (consumer.can_use_external_input() || (ordered && count == 1 && consumer.can_push_batches()))
        {
            preferred = preferred.or_else(|| consumer.batch_sink_size());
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
            preferred = preferred.or_else(|| consumer.batch_sink_size());
            consumer.dependencies.retain(|&dep| dep != producer);
            buffered.push(index);
        }
    }
    let exchange = if buffered.is_empty() {
        None
    } else {
        let batch_scan = ordered
            && buffered
                .iter()
                .all(|&i| pipelines[i].sink.required_partition_info().batch_index);
        let exchange = Arc::new(CteExchange::new(
            buffered.len(),
            producers.len(),
            batch_scan,
            preferred,
        ));
        for (slot, &index) in buffered.iter().enumerate() {
            let consumer = Arc::get_mut(&mut pipelines[index])
                .ok_or_else(|| Error::internal("Buffered consumer already shared"))?;
            consumer.buffered_input = Some((Arc::clone(&exchange), slot));
        }
        Some(exchange)
    };
    let materialized = count
        .checked_sub(direct.len() + buffered.len())
        .ok_or_else(|| Error::internal("Too many CTE consumers"))?;
    for &i in producers {
        let pipeline = Arc::get_mut(&mut pipelines[i])
            .ok_or_else(|| Error::internal("CTE producer pipeline already shared"))?;
        pipeline.dependencies.extend_from_slice(&prerequisites);
        pipeline.materialized_consumers = materialized;
        pipeline.direct_consumers.clone_from(&direct);
        pipeline.buffered_output.clone_from(&exchange);
        pipeline.preferred_batch_size = preferred;
    }
    Ok(())
}
