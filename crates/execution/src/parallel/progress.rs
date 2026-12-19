//! Verify operator progress while a query runs (DuckDB's `ProgressVerifier`).
//! Workers sample under a per-pipeline lock so concurrent calls cannot
//! publish a later fraction before an earlier one. Disabled by default.

use std::collections::HashSet;
use std::sync::{Arc, Mutex, PoisonError};

use roastedduck_common::{Error, Result};
use roastedduck_function::logging::{ClientLogger, LogLevel, LogScope};
use roastedduck_types::Value;

use super::pipeline::{Pipeline, SharedState};
use crate::QueryClient;

const EPSILON: f64 = 1e-6;
const COMPLETE: f64 = 1.0 - 1e-3;
const GRANULARITY: u64 = 16_384;
const LOG_NAME: &str = "ProgressVerification";

#[derive(Clone, Debug)]
pub struct ProgressVerification {
    fail_on_error: bool,
    ignore: HashSet<String>,
}

impl ProgressVerification {
    pub fn new(fail_on_error: bool, ignore: &str) -> Self {
        Self {
            fail_on_error,
            ignore: ignore
                .split(',')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(str::to_ascii_uppercase)
                .collect(),
        }
    }

    pub(super) fn verify(&self, pipelines: &[Arc<Pipeline>], client: &QueryClient) -> Result<()> {
        let mut seen = HashSet::new();
        let mut errors = String::new();
        let mut keys = Vec::new();
        for pipeline in pipelines {
            let Some(trace) = pipeline.progress_trace.get() else {
                continue;
            };
            let run = std::mem::take(&mut *trace.lock().unwrap_or_else(PoisonError::into_inner));
            if run.samples.is_empty() {
                continue;
            }
            let source = if pipeline.source.name() == "TABLE_SCAN" {
                pipeline.source.explain_name()
            } else {
                pipeline.source.name().to_owned()
            };
            let sink = pipeline.sink.name();
            let name = format!("{source} -> {sink}");
            let final_sample = if let Some(state) = pipeline.source_state() {
                Some(pipeline.sample(&state, client, run.rows)?)
            } else {
                None
            };
            for violation in run.check(final_sample) {
                let op = if violation.sink { sink } else { &source };
                let rule = violation.invariant;
                let key = format!("{rule}:{op}");
                if !seen.insert(key.clone()) {
                    continue;
                }
                if !self.fail_on_error
                    || rule == "INACCURATE"
                    || self.ignore.contains(&key)
                    || self.ignore.contains(rule)
                    || self.ignore.contains(&format!("*:{op}"))
                {
                    if let Some(logger) = client.logger.as_deref() {
                        violation.log(logger, op, &name)?;
                    }
                } else {
                    use std::fmt::Write;
                    let _ = write!(
                        errors,
                        "\n- {rule} [{op}] in pipeline {name}: {}",
                        violation.detail
                    );
                    keys.push(key);
                }
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(Error::invalid_input(format!(
                "Progress verification failed:{errors}\nIgnore with SET debug_verify_progress_ignore='{}'",
                keys.join(",")
            )))
        }
    }
}

#[derive(Debug)]
struct Violation {
    invariant: &'static str,
    sink: bool,
    detail: String,
}

impl Violation {
    fn log(&self, logger: &dyn ClientLogger, operator: &str, pipeline: &str) -> Result<()> {
        if !logger.should_log(LogScope::Connection, LOG_NAME, LogLevel::Info) {
            return Ok(());
        }
        let message = Value::struct_value(vec![
            ("invariant".into(), Value::varchar(self.invariant)),
            ("operator".into(), Value::varchar(operator)),
            ("pipeline".into(), Value::varchar(pipeline)),
            ("detail".into(), Value::varchar(&self.detail)),
        ]);
        logger.write_log(
            LogScope::Connection,
            LOG_NAME,
            LogLevel::Info,
            &message.to_varchar()?,
        )
    }
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    rows: u64,
    source: Option<f64>,
    pipeline: Option<f64>,
}

impl Sample {
    fn fraction(self, sink: bool) -> Option<f64> {
        if sink { self.pipeline } else { self.source }
    }
}

#[derive(Debug, Default)]
pub(super) struct Run {
    rows: u64,
    samples: Vec<Sample>,
    early_exit: bool,
}

fn well_formed(fraction: f64) -> bool {
    fraction.is_finite() && (0.0..=1.0 + 2.0 * EPSILON).contains(&fraction)
}

fn percent(value: f64) -> String {
    format!("{:.1}%", value * 100.0)
}

impl Run {
    #[allow(clippy::cast_precision_loss, reason = "fractions of source rows")]
    fn check(&self, final_sample: Option<Sample>) -> Vec<Violation> {
        let mut result = Vec::new();
        let chunks = self.samples.len();
        let complete = !self.early_exit && final_sample.is_some();
        let mut decreased = false;
        let mut stalled = false;
        for sink in [false, true] {
            let role = if sink { "pipeline" } else { "source" };
            let mut previous: Option<f64> = None;
            let mut minimum = 2.0_f64;
            let mut maximum = -1.0_f64;
            let mut valid = 0;
            let mut unsupported = false;
            let mut malformed = false;
            let mut worst = (0.0, 0.0, 0);
            for (i, sample) in self.samples.iter().copied().chain(final_sample).enumerate() {
                if sink && !sample.source.is_some_and(well_formed) {
                    continue;
                }
                let Some(value) = sample.fraction(sink) else {
                    if i < chunks && chunks >= 2 && !unsupported {
                        unsupported = true;
                        result.push(Violation {
                            invariant: if sink {
                                "UNSUPPORTED_SINK"
                            } else {
                                "UNSUPPORTED_SOURCE"
                            },
                            sink,
                            detail: format!("invalid progress after {} of {chunks} chunks", i + 1),
                        });
                    }
                    continue;
                };
                if !well_formed(value) {
                    if !malformed {
                        malformed = true;
                        result.push(Violation {
                            invariant: if sink {
                                "MALFORMED_SINK"
                            } else {
                                "MALFORMED_SOURCE"
                            },
                            sink,
                            detail: format!("done={value}, total=1"),
                        });
                    }
                    continue;
                }
                let value = value.min(1.0);
                if let Some(last) = previous
                    && value < last - EPSILON
                    && !decreased
                {
                    decreased = true;
                    result.push(Violation {
                        invariant: "NON_MONOTONIC",
                        sink,
                        detail: format!(
                            "{role} progress decreased from {} to {} at sample {}",
                            percent(last),
                            percent(value),
                            i + 1
                        ),
                    });
                }
                previous = Some(value);
                if i == chunks {
                    continue;
                }
                valid += 1;
                minimum = minimum.min(value);
                maximum = maximum.max(value);
                if complete && !sink && self.rows >= GRANULARITY {
                    let error = (value - sample.rows as f64 / self.rows as f64).abs();
                    if error > worst.0 {
                        worst = (error, value, sample.rows);
                    }
                }
            }
            if self.rows >= GRANULARITY
                && valid > 1
                && maximum - minimum < EPSILON
                && minimum < COMPLETE
                && !stalled
            {
                stalled = true;
                result.push(Violation {
                    invariant: "STALLED",
                    sink,
                    detail: format!("{role} progress stuck at {} for {valid} chunks", percent(minimum)),
                });
            }
            if worst.0 > 0.5 {
                result.push(Violation {
                    invariant: "INACCURATE",
                    sink,
                    detail: format!(
                        "source reported {} after {} of the rows ({} of {})",
                        percent(worst.1),
                        percent(worst.2 as f64 / self.rows as f64),
                        worst.2,
                        self.rows
                    ),
                });
            }
        }
        if chunks >= 2
            && complete
            && let Some(Sample {
                source: Some(source),
                pipeline: Some(fraction),
                ..
            }) = final_sample
            && fraction < COMPLETE
        {
            result.push(Violation {
                invariant: "INCOMPLETE",
                sink: source >= COMPLETE,
                detail: format!(
                    "finished at {} (source {}) after {chunks} chunks",
                    percent(fraction),
                    percent(source)
                ),
            });
        }
        result
    }
}

impl Pipeline {
    pub(super) fn source_progress(&self, state: &SharedState, client: &QueryClient) -> Result<Option<f64>> {
        if let Some((exchange, index)) = &self.buffered_input {
            return Ok(Some(
                exchange.progress(*index, client.estimates.get(&self.source)),
            ));
        }
        let source = self
            .source
            .as_source()
            .ok_or_else(|| Error::internal("Pipeline without source"))?;
        source.progress(state.as_ref())
    }

    fn sample(&self, state: &SharedState, client: &QueryClient, rows: u64) -> Result<Sample> {
        let source = self.source_progress(state, client)?;
        let pipeline = source.and_then(|value| self.sink.sink_progress(value));
        Ok(Sample {
            rows,
            source,
            pipeline,
        })
    }

    pub(super) fn enable_progress_trace(&self) {
        self.progress_trace.get_or_init(|| Mutex::new(Run::default()));
    }

    pub(super) fn sample_progress(
        &self,
        state: &SharedState,
        client: &QueryClient,
        count: usize,
    ) -> Result<()> {
        if count > 0
            && let Some(trace) = self.progress_trace.get()
        {
            let mut run = trace.lock().unwrap_or_else(PoisonError::into_inner);
            run.rows += count as u64;
            let sample = self.sample(state, client, run.rows)?;
            run.samples.push(sample);
        }
        Ok(())
    }

    pub(super) fn early_exit(&self) {
        if let Some(trace) = self.progress_trace.get() {
            trace.lock().unwrap_or_else(PoisonError::into_inner).early_exit = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Run, Sample};

    fn sample(rows: u64, source: f64, pipeline: f64) -> Sample {
        Sample {
            rows,
            source: Some(source),
            pipeline: Some(pipeline),
        }
    }

    #[test]
    fn malformed_and_missing_progress_are_attributed_to_the_correct_operator() {
        let invalid = Sample {
            rows: 4,
            source: Some(0.1),
            pipeline: None,
        };
        let mut run = Run {
            rows: 8,
            samples: vec![invalid],
            early_exit: false,
        };
        assert!(run.check(None).is_empty());
        run.samples.push(sample(8, f64::NAN, f64::NAN));
        let errors = run.check(None);
        let errors: Vec<_> = errors.iter().map(|v| (v.invariant, v.sink)).collect();
        assert_eq!(errors, [("MALFORMED_SOURCE", false), ("UNSUPPORTED_SINK", true)]);
        let run = Run {
            rows: 8,
            samples: vec![sample(8, 0.5, 1.1)],
            early_exit: false,
        };
        let errors = run.check(None);
        assert_eq!(errors[0].invariant, "MALFORMED_SINK");
        assert!(errors[0].sink);
    }

    #[test]
    fn early_exit_only_exempts_completion() {
        let mut run = Run {
            rows: 200,
            samples: vec![sample(100, 0.2, 0.2), sample(200, 0.5, 0.4)],
            early_exit: false,
        };
        let final_sample = Some(sample(200, 0.8, 0.6));
        assert_eq!(run.check(final_sample)[0].invariant, "INCOMPLETE");
        run.early_exit = true;
        assert!(run.check(final_sample).is_empty());
        let errors = run.check(Some(sample(200, 0.7, 0.3)));
        assert_eq!(errors[0].invariant, "NON_MONOTONIC");
        assert!(errors[0].sink);
        let errors = run.check(Some(sample(200, 0.25, 0.1)));
        assert_eq!(errors.len(), 1);
        assert!(!errors[0].sink);
    }

    #[test]
    fn stalled_and_inaccurate_use_only_the_output_samples() {
        let mut run = Run {
            rows: 16384,
            samples: vec![sample(1, 0.2, 0.2), sample(16384, 0.2, 0.2)],
            early_exit: false,
        };
        let final_sample = Some(sample(16384, 1.0, 1.0));
        let errors = run.check(final_sample);
        let rules: Vec<_> = errors.iter().map(|v| v.invariant).collect();
        assert_eq!(rules, ["STALLED", "INACCURATE"]);
        run.rows = 16383;
        assert!(run.check(final_sample).is_empty());
        run.rows = 16384;
        run.samples = vec![sample(1, 1.0, 1.0), sample(16384, 1.0, 1.0)];
        let errors = run.check(final_sample);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].invariant, "INACCURATE");
    }
}
