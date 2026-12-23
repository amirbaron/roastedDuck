//! The progress bar on standard output (DuckDB's `TerminalProgressBarDisplay`).

use super::{ProgressBarDisplay, format_eta, format_progress_bar};
use roastedduck_common::Result;
use std::io::Write;
use std::time::Instant;

/// DuckDB's marker of an unknown time, `INT_MAX` seconds.
const UNKNOWN: f64 = 2_147_483_647.0;
/// The weight of a new rate, and of a new end, against those before.
const SMOOTHING: f64 = 0.3;

pub(super) struct TerminalDisplay {
    started: Instant,
    /// The percentage and the seconds remaining printed last.
    displayed: Option<(i32, u64)>,
    remaining: RemainingTime,
}

impl TerminalDisplay {
    pub(super) fn new() -> Self {
        Self {
            started: Instant::now(),
            displayed: None,
            remaining: RemainingTime::default(),
        }
    }
}

impl ProgressBarDisplay for TerminalDisplay {
    fn update(&mut self, percentage: f64) -> Result<()> {
        let elapsed = self.started.elapsed().as_secs_f64();
        let remaining = self.remaining.estimate(percentage, elapsed).min(UNKNOWN);
        let percentage = percentage.clamp(0.0, 100.0) as i32;
        let displayed = (percentage, remaining as u64);
        if self.displayed != Some(displayed) {
            print(&line(percentage, remaining, false));
            self.displayed = Some(displayed);
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<()> {
        let elapsed = self.started.elapsed().as_secs_f64();
        print(&(line(100, elapsed, true) + "\n"));
        Ok(())
    }
}

/// A closed standard output fails no query.
fn print(text: &str) {
    let mut output = std::io::stdout().lock();
    let _ = output.write_all(text.as_bytes()).and_then(|()| output.flush());
}

fn line(percentage: i32, seconds: f64, elapsed: bool) -> String {
    let bar = format_progress_bar(percentage);
    format!("\r{percentage:>3}% {bar} {}", format_eta(seconds, elapsed))
}

/// The smoothed estimate of the time a query still needs.
#[derive(Default)]
struct RemainingTime {
    sample: Option<Sample>,
}

struct Sample {
    percentage: f64,
    /// When the percentage last changed, and when it was last looked at.
    changed: f64,
    seen: f64,
    progress_per_second: f64,
    completion: f64,
}

impl RemainingTime {
    fn estimate(&mut self, percentage: f64, elapsed: f64) -> f64 {
        let baseline = remaining_seconds(percentage, elapsed, 0.0);
        if percentage <= 0.0 || elapsed <= 0.0 || percentage >= 100.0 {
            return baseline;
        }
        let sample = self
            .sample
            .as_mut()
            .filter(|sample| percentage >= sample.percentage && elapsed > sample.seen);
        let Some(sample) = sample else {
            // The first look, or the progress of another operation.
            self.sample = Some(Sample {
                percentage,
                changed: elapsed,
                seen: elapsed,
                progress_per_second: 0.0,
                completion: elapsed + baseline,
            });
            return baseline;
        };
        if percentage > sample.percentage {
            let observed = (percentage - sample.percentage) / (elapsed - sample.changed);
            sample.progress_per_second = if sample.progress_per_second <= 0.0 {
                observed
            } else {
                SMOOTHING * observed + (1.0 - SMOOTHING) * sample.progress_per_second
            };
            sample.percentage = percentage;
            sample.changed = elapsed;
        }
        let completion = elapsed + remaining_seconds(percentage, elapsed, sample.progress_per_second);
        // The end is smoothed rather than the time to it, so that the estimate counts down between
        // samples, and it moves out no faster than the clock.
        sample.completion = if completion < sample.completion {
            SMOOTHING * completion + (1.0 - SMOOTHING) * sample.completion
        } else {
            completion.min(sample.completion + elapsed - sample.seen)
        };
        sample.seen = elapsed;
        (sample.completion - elapsed).max(0.0)
    }
}

/// The time remaining at the overall rate, which the observed one corrects by at most a factor of two.
fn remaining_seconds(percentage: f64, elapsed: f64, observed_per_second: f64) -> f64 {
    if percentage <= 0.0 || elapsed <= 0.0 {
        return UNKNOWN;
    }
    if percentage >= 100.0 {
        return 0.0;
    }
    let overall = elapsed * ((100.0 - percentage) / percentage);
    if observed_per_second <= 0.0 {
        return overall;
    }
    ((100.0 - percentage) / observed_per_second).clamp(overall * 0.5, overall * 2.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_line_keeps_its_width() {
        assert!(line(7, 3.0, false).starts_with("\r  7% ▕"));
        assert!(line(100, 3.0, true).ends_with("(00:00:03.00 elapsed)     "));
        assert_eq!(
            line(7, UNKNOWN, false).chars().count(),
            line(100, 3.0, true).chars().count()
        );
    }

    #[test]
    fn the_estimate_counts_down_and_never_jumps_out() {
        let mut remaining = RemainingTime::default();
        assert!((remaining.estimate(10.0, 1.0) - 9.0).abs() < 1e-9);
        // Without progress the end moves out with the clock.
        assert!((remaining.estimate(10.0, 2.0) - 9.0).abs() < 1e-9);
        assert!(remaining.estimate(50.0, 3.0) < 9.0);
        assert!(remaining.estimate(100.0, 4.0).abs() < 1e-9);
    }
}
