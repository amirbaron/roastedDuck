//! Driver-only filesystem latency injection. The ordinary library build
//! compiles out the model and leaves no access to thread-local state.

#[cfg(not(feature = "debug-fs"))]
#[inline]
pub fn delay() -> roastedduck_common::Result<()> {
    Ok(())
}

#[cfg(feature = "debug-fs")]
pub use enabled::{delay, options};

#[cfg(feature = "debug-fs")]
mod enabled {
    use std::sync::{Arc, Mutex, PoisonError};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use roastedduck_common::{Error, Result};
    use roastedduck_types::{LogicalType, Value};

    use crate::logging::{LogLevel, LogScope};
    use crate::random::RandomEngine;
    use crate::{ExtensionOption, ObjectCache};

    const KEY: &str = "debug_fs_instance";
    const MEAN: &str = "debug_fs_delay_mean_ms";
    const STDDEV: &str = "debug_fs_delay_stddev_ms";
    const SEED: &str = "debug_fs_random_seed";

    #[derive(Default)]
    struct Model {
        mean: f64,
        stddev: f64,
        seed: Option<u64>,
        random: Option<RandomEngine>,
    }

    impl Model {
        fn set(&mut self, key: &str, value: &Value) -> Result<()> {
            if key == SEED {
                if self.random.is_some() && !value.is_null() {
                    return Err(Error::invalid_input(
                        "Cannot change debug_fs_random_seed after the random engine has been initialized",
                    ));
                }
                self.seed = value.as_u64();
            } else {
                let delay = value
                    .as_f64()
                    .filter(|v| v.is_finite() && *v >= 0.0)
                    .ok_or_else(|| {
                        Error::invalid_input(format!(
                            "Invalid option for {key}: value must be greater than or equal to 0"
                        ))
                    })?;
                if key == MEAN {
                    self.mean = delay;
                } else {
                    self.stddev = delay;
                }
            }
            Ok(())
        }

        /// Return the chosen seed exactly once, at the first delayed operation.
        fn sample(&mut self) -> (u64, Option<u64>) {
            if self.mean == 0.0 {
                return (0, None);
            }
            let mut initialized = None;
            let random = self.random.get_or_insert_with(|| {
                let seed = self.seed.unwrap_or_else(|| {
                    u64::try_from(
                        SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_micros(),
                    )
                    .unwrap_or(u64::MAX)
                });
                initialized = Some(seed);
                RandomEngine::new(seed)
            });
            let millis = if self.stddev == 0.0 {
                self.mean
            } else {
                // IoLatencyModel uses a log-normal sample with the requested
                // arithmetic mean and deviation, and two consecutive PCG draws.
                let variance = self.stddev * self.stddev;
                let sigma = (1.0 + variance / (self.mean * self.mean)).ln().sqrt();
                let mu = self.mean.ln() - 0.5 * sigma * sigma;
                let mut u = random.next_random();
                while u <= 0.0 {
                    u = random.next_random();
                }
                let z = (-2.0 * u.ln()).sqrt() * (std::f64::consts::TAU * random.next_random()).cos();
                (mu + sigma * z).exp()
            };
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "SleepMs takes whole nonnegative milliseconds"
            )]
            let millis = millis as u64;
            (millis, initialized)
        }
    }

    /// Return options sharing one model across every connection on this database.
    pub fn options(cache: &ObjectCache) -> Vec<ExtensionOption> {
        let model = cache.get_or_insert_with(KEY, Mutex::<Model>::default);
        [
            (MEAN, "Mean latency (ms) for filesystem operations.", LogicalType::DOUBLE, Value::double(0.0)),
            (STDDEV, "Standard deviation (ms) for filesystem operation latency.", LogicalType::DOUBLE, Value::double(0.0)),
            (SEED, "Random seed for filesystem latency sampling, it should be set before the first I/O operation; defaults to the current timestamp.", LogicalType::UBIGINT, Value::null(LogicalType::UBIGINT)),
        ].into_iter().map(|(key, description, input_type, default_value)| {
            let model = Arc::clone(&model);
            ExtensionOption {
                name: key.to_owned(), description: description.to_owned(), input_type, default_value,
                global_by_default: false,
                set_function: Some(Arc::new(move |value| model.lock().unwrap_or_else(PoisonError::into_inner).set(key, value))),
            }
        }).collect()
    }

    /// Apply at physical opens and reads/writes, never on a cache hit.
    /// Do not hold the generator lock during sleep or a logging callback.
    pub fn delay() -> Result<()> {
        let Some(client) = crate::file_system::opener() else {
            return Ok(());
        };
        let Some(model) = client
            .object_cache()
            .and_then(|cache| cache.get::<Mutex<Model>>(KEY))
        else {
            return Ok(());
        };
        let (mut millis, seed) = model.lock().unwrap_or_else(PoisonError::into_inner).sample();
        if let Some(seed) = seed
            && let Some(logger) = client.logger()
            && logger.should_log(LogScope::Database, "", LogLevel::Info)
        {
            logger.write_log(
                LogScope::Database,
                "",
                LogLevel::Info,
                &format!("DebugFileSystem initialized with random seed: {seed}"),
            )?;
        }
        while millis > 0 {
            let step = millis.min(10);
            std::thread::sleep(Duration::from_millis(step));
            millis -= step;
            client.interrupt_check()?;
        }
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn sampling_is_lazy_and_repeatable() -> Result<()> {
            let mut a = Model::default();
            assert_eq!(a.sample(), (0, None));
            a.set(SEED, &Value::ubigint(424_242))?;
            a.set(MEAN, &Value::double(5.0))?;
            assert_eq!(a.sample(), (5, Some(424_242)));
            assert!(a.set(SEED, &Value::ubigint(42)).is_err());
            assert!(a.set(MEAN, &Value::double(-1.0)).is_err());
            a.set(STDDEV, &Value::double(5.0))?;
            let mut b = Model::default();
            b.set(SEED, &Value::ubigint(424_242))?;
            b.set(MEAN, &Value::double(5.0))?;
            b.set(STDDEV, &Value::double(5.0))?;
            let samples: Vec<_> = (0..64).map(|_| a.sample().0).collect();
            assert!(samples.iter().any(|&n| n != 5));
            assert_eq!(samples, (0..64).map(|_| b.sample().0).collect::<Vec<_>>());
            Ok(())
        }
    }
}
