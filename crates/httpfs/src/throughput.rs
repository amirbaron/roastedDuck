//! What the range requests of a handle say about the network
//! (`HTTPFileHandle::RecordNetworkSample`).

#[derive(Debug, Default)]
pub(crate) struct NetworkThroughput {
    samples: u64,
    latency: f64,
    bandwidth: f64,
}

impl NetworkThroughput {
    pub(crate) fn record(&mut self, bytes: u64, latency: f64, total: f64) {
        const MIN_BANDWIDTH_SAMPLE_BYTES: u64 = 1 << 16;
        if total <= 0.0 {
            return;
        }
        self.samples += 1;
        let weight = (1.0 / self.samples as f64).max(0.2);
        let update = |previous: f64, sample: f64| {
            if previous <= 0.0 {
                sample
            } else {
                weight * sample + (1.0 - weight) * previous
            }
        };
        if latency > 0.0 {
            self.latency = update(self.latency, latency);
        }
        let transfer = total - latency;
        if bytes >= MIN_BANDWIDTH_SAMPLE_BYTES && transfer > 0.0 {
            self.bandwidth = update(self.bandwidth, bytes as f64 / transfer);
        }
    }

    /// The latency in seconds and the bandwidth in bytes per second.
    pub(crate) fn estimate(&self) -> Option<(f64, f64)> {
        (self.latency > 0.0 && self.bandwidth > 0.0).then_some((self.latency, self.bandwidth))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn range_estimates_separate_response_latency_from_transfer_time() {
        let mut measurements = NetworkThroughput::default();
        measurements.record(65_535, 0.25, 0.5);
        assert_eq!(measurements.estimate(), None);
        measurements.record(65_536, 0.75, 1.0);
        assert_eq!(measurements.estimate(), Some((0.5, 262_144.0)));
        // Three short reads refine latency but cannot lower the bandwidth estimate.
        for _ in 0..3 {
            measurements.record(1024, 0.5, 2.0);
        }
        measurements.record(65_536, 0.25, 0.75);
        let (latency, bandwidth) = measurements.estimate().unwrap();
        assert!((latency - 0.45).abs() < 1e-12);
        assert!((bandwidth - 235_929.6).abs() < 1e-8);
    }
}
