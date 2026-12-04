use serde::{Deserialize, Serialize};

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Sample {
    pub timestamp: i64,
    pub simulated: bool,
    pub observed: bool,
    pub active_profile: Option<String>,
    pub backend_status: String,
    pub gateway_available: Option<bool>,
    pub uptime_seconds: Option<u64>,
    pub active_requests: Option<u64>,
    pub runtime_epoch: Option<u64>,
    pub prompt_counter: Option<u64>,
    pub decode_counter: Option<u64>,
    pub queued_requests: Option<u64>,
    pub decode_tokens_per_second: Option<f64>,
    pub prompt_tokens_per_second: Option<f64>,
    pub ttft_ms: Option<f64>,
    pub host_available_bytes: Option<u64>,
    pub runtime_memory_bytes: Option<u64>,
    pub soc_watts: Option<f64>,
    pub power_sensor: Option<String>,
    pub disk_available_bytes: Option<u64>,
    pub gpu_busy_percent: Option<u64>,
    pub gpu_temperature_celsius: Option<f64>,
    pub host_memory_pressure_percent: Option<f64>,
    pub service_oom_kills: Option<u64>,
    pub kv_cache_fraction: Option<f64>,
    pub timings: Option<RuntimeTimings>,
    pub request_counts: Option<RequestCounts>,
    pub request_window: Option<RequestWindow>,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct RequestCounts {
    pub finished: Option<u64>,
    pub completed: Option<u64>,
    pub failed: Option<u64>,
    pub cancelled: Option<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct RequestWindow {
    pub counts: RequestCounts,
    pub seconds: i64,
}

impl RequestCounts {
    fn since(&self, previous: &Self) -> Self {
        let delta = |after: Option<u64>, before: Option<u64>| after?.checked_sub(before?);
        Self {
            finished: delta(self.finished, previous.finished),
            completed: delta(self.completed, previous.completed),
            failed: delta(self.failed, previous.failed),
            cancelled: delta(self.cancelled, previous.cancelled),
        }
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct RuntimeTimings {
    pub first_token: Option<Timing>,
    pub inter_token: Option<Timing>,
    pub end_to_end: Option<Timing>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Timing {
    pub total_seconds: f64,
    pub count: u64,
    pub recent: Option<MeanLatency>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct MeanLatency {
    pub milliseconds: f64,
    pub samples: u64,
    pub window_seconds: i64,
}

impl Timing {
    fn with_previous(&mut self, previous: Option<&Timing>, window_seconds: i64) {
        self.recent = previous.and_then(|before| {
            let samples = self.count.checked_sub(before.count)?;
            let total = self.total_seconds - before.total_seconds;
            (samples > 0 && total.is_finite() && total >= 0.0).then(|| MeanLatency {
                milliseconds: total * 1000.0 / samples as f64,
                samples,
                window_seconds,
            })
        });
    }
}

impl Sample {
    pub fn with_rates(mut self, previous: &Self) -> Self {
        let seconds = self.timestamp - previous.timestamp;
        if self.runtime_epoch.is_some()
            && self.runtime_epoch == previous.runtime_epoch
            && self.active_profile.is_some()
            && self.active_profile == previous.active_profile
            && (1..=25).contains(&seconds)
        {
            let rate = |before: Option<u64>, after: Option<u64>| {
                Some(after?.checked_sub(before?)? as f64 / seconds as f64)
            };
            self.prompt_tokens_per_second = rate(previous.prompt_counter, self.prompt_counter);
            self.decode_tokens_per_second = rate(previous.decode_counter, self.decode_counter);
            if let (Some(current), Some(before)) = (&self.request_counts, &previous.request_counts)
            {
                self.request_window = Some(RequestWindow {
                    counts: current.since(before),
                    seconds,
                });
            }
            if let (Some(current), Some(before)) = (&mut self.timings, &previous.timings) {
                for (now, old) in [
                    (&mut current.first_token, &before.first_token),
                    (&mut current.inter_token, &before.inter_token),
                    (&mut current.end_to_end, &before.end_to_end),
                ] {
                    if let Some(now) = now {
                        now.with_previous(old.as_ref(), seconds);
                    }
                }
                self.ttft_ms = current
                    .first_token
                    .as_ref()
                    .and_then(|timing| timing.recent.as_ref().map(|recent| recent.milliseconds));
            }
        }
        self
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BenchmarkReading {
    pub prompt_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub prefill_tokens_per_second: Option<f64>,
    pub decode_tokens_per_second: Option<f64>,
    pub ttft_ms: Option<f64>,
    pub elapsed_ms: f64,
    pub runtime_memory_bytes: Option<u64>,
    pub power_samples: Vec<(f64, f64)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Energy {
    pub joules: f64,
    pub watt_hours: f64,
    pub joules_per_output_token: Option<f64>,
    pub coverage: f64,
}

pub fn integrate(
    samples: &[(f64, f64)],
    start: f64,
    end: f64,
    max_gap: f64,
    output_tokens: u64,
) -> Option<Energy> {
    if !start.is_finite()
        || !end.is_finite()
        || end <= start
        || !max_gap.is_finite()
        || max_gap <= 0.0
        || samples
            .iter()
            .any(|(at, watts)| !at.is_finite() || !watts.is_finite() || *watts < 0.0)
        || samples.windows(2).any(|pair| pair[0].0 >= pair[1].0)
    {
        return None;
    }
    let mut covered = 0.0;
    let mut joules = 0.0;
    for pair in samples.windows(2) {
        let [(at, power), (next, next_power)] = [pair[0], pair[1]];
        let span = next - at;
        let from = at.max(start);
        let to = next.min(end);
        if span > max_gap || to <= from {
            continue;
        }
        let interpolate = |time| power + (next_power - power) * (time - at) / span;
        joules += (interpolate(from) + interpolate(to)) * 0.5 * (to - from);
        covered += to - from;
    }
    (covered > 0.0 && joules.is_finite()).then_some(Energy {
        joules,
        watt_hours: joules / 3600.0,
        joules_per_output_token: (output_tokens > 0 && covered >= end - start)
            .then(|| joules / output_tokens as f64),
        coverage: covered / (end - start),
    })
}

#[derive(Clone, Serialize, Deserialize)]
pub struct Benchmark {
    pub profile: String,
    pub model_revision: String,
    pub artifact_digests: Vec<String>,
    pub runtime_image: String,
    pub tokenizer: String,
    pub simulated: bool,
    pub workload: String,
    pub timestamp: i64,
    pub concurrency: u8,
    pub warm: bool,
    pub context: i64,
    pub prompt_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub prefill_tokens_per_second: Option<f64>,
    pub decode_tokens_per_second: Option<f64>,
    pub ttft_ms: Option<f64>,
    pub elapsed_ms: Option<f64>,
    pub runtime_memory_bytes: Option<u64>,
    pub avg_soc_watts: Option<f64>,
    pub energy: Option<Energy>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcome_window_preserves_unavailable_and_rejects_resets_and_long_gaps() {
        let before = Sample {
            timestamp: 100,
            runtime_epoch: Some(7),
            active_profile: Some("example".into()),
            request_counts: Some(RequestCounts {
                finished: Some(10),
                completed: Some(8),
                failed: Some(2),
                cancelled: None,
            }),
            ..Sample::default()
        };
        let after = Sample {
            timestamp: 110,
            request_counts: Some(RequestCounts {
                finished: Some(12),
                completed: Some(8),
                failed: Some(1),
                cancelled: Some(1),
            }),
            ..before.clone()
        };
        let window = after.clone().with_rates(&before).request_window.unwrap();
        assert_eq!(window.seconds, 10);
        assert_eq!(window.counts.finished, Some(2));
        assert_eq!(window.counts.completed, Some(0));
        assert_eq!(window.counts.failed, None);
        assert_eq!(window.counts.cancelled, None);
        let late = Sample {
            timestamp: 126,
            ..after.clone()
        };
        assert!(late.with_rates(&before).request_window.is_none());
        let restarted = Sample {
            runtime_epoch: Some(8),
            ..after
        };
        assert!(restarted.with_rates(&before).request_window.is_none());
    }
    #[test]
    fn rates_require_same_runtime_and_monotonic_counter() {
        let previous = Sample {
            timestamp: 10,
            runtime_epoch: Some(7),
            active_profile: Some("model".into()),
            prompt_counter: Some(100),
            decode_counter: Some(500),
            ..Sample::default()
        };
        let latest = Sample {
            timestamp: 20,
            prompt_counter: Some(260),
            decode_counter: Some(490),
            ..previous.clone()
        };
        let rates = latest.clone().with_rates(&previous);
        assert_eq!(rates.prompt_tokens_per_second, Some(16.0));
        assert!(rates.decode_tokens_per_second.is_none());
        let restarted = Sample {
            runtime_epoch: Some(8),
            ..latest
        };
        assert!(
            restarted
                .with_rates(&previous)
                .prompt_tokens_per_second
                .is_none()
        );
    }

    #[test]
    fn energy_fixture() {
        let result = integrate(&[(0.0, 50.0), (10.0, 50.0)], 0.0, 10.0, 10.0, 100).unwrap();
        assert_eq!(result.joules, 500.0);
        assert!((result.watt_hours - 0.139).abs() < 0.001);
        assert_eq!(result.joules_per_output_token, Some(5.0));
        assert!(integrate(&[(0.0, 50.0), (10.0, 50.0)], 0.0, 10.0, 4.0, 100).is_none());
        let partial = integrate(&[(0.0, 50.0), (5.0, 50.0)], 0.0, 10.0, 5.0, 100).unwrap();
        assert_eq!(partial.coverage, 0.5);
        assert_eq!(partial.joules_per_output_token, None);
        assert_eq!(
            integrate(&[(0.0, 0.0), (1.0, 0.0)], 0.0, 1.0, 1.0, 0)
                .unwrap()
                .joules_per_output_token,
            None
        );
    }

    #[test]
    fn latency_uses_window_deltas_and_ignores_counter_resets() {
        let previous = Sample {
            timestamp: 10,
            active_profile: Some("test".into()),
            runtime_epoch: Some(42),
            timings: Some(RuntimeTimings {
                first_token: Some(Timing {
                    total_seconds: 10.0,
                    count: 5,
                    recent: None,
                }),
                ..RuntimeTimings::default()
            }),
            ..Sample::default()
        };
        let mut next = previous.clone();
        next.timestamp = 20;
        let first_token = next.timings.as_mut().unwrap().first_token.as_mut().unwrap();
        first_token.total_seconds = 10.5;
        first_token.count = 7;
        let calculated = next.clone().with_rates(&previous);
        let window = calculated
            .timings
            .unwrap()
            .first_token
            .unwrap()
            .recent
            .unwrap();
        assert_eq!(window.milliseconds, 250.0);
        assert_eq!(window.samples, 2);
        assert_eq!(window.window_seconds, 10);
        next.timings
            .as_mut()
            .unwrap()
            .first_token
            .as_mut()
            .unwrap()
            .count = 0;
        assert!(next.with_rates(&previous).ttft_ms.is_none());
    }
}
