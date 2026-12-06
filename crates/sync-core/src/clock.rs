use std::collections::VecDeque;

/// Single 4-timestamp NTP/PTP clock synchronization sample.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClockSample {
    /// Client monotonic time at midpoint `(t0 + t3) / 2`.
    pub client_mid_ms: f64,
    /// Estimated offset such that `server_ms ≈ client_ms + offset_ms`.
    pub offset_ms: f64,
    /// Network round-trip time excluding server processing time.
    pub rtt_ms: f64,
}

/// Current estimated clock synchronization quality.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ClockEstimate {
    /// Offset to add to local monotonic clock (`performance.now()`) to obtain server time.
    pub offset_ms: f64,
    /// Estimated linear drift slope (ms of server drift per ms of local clock, i.e. ~0.0 ± 1e-4).
    pub drift_slope: f64,
    /// Reference local monotonic time where `offset_ms` is anchored.
    pub ref_client_ms: f64,
    /// Best (lowest) RTT in the current window.
    pub min_rtt_ms: f64,
    /// Most recent RTT.
    pub last_rtt_ms: f64,
    /// Inter-sample RTT jitter (ms).
    pub jitter_ms: f64,
    /// Upper-bound clock uncertainty (`min_rtt / 2 + dispersion`, in ms).
    pub uncertainty_ms: f64,
    /// Total valid samples collected.
    pub sample_count: usize,
}

/// High-precision NTP/PTP clock synchronizer.
///
/// Uses a minimum-RTT sliding window (RFC 5905 style) combined with a trimmed median
/// and bounded linear drift regression so asymmetric congestion spikes never pull
/// the synchronized clock off-target.
#[derive(Debug, Clone)]
pub struct ClockSyncEngine {
    window_size: usize,
    samples: VecDeque<ClockSample>,
    estimate: ClockEstimate,
    last_rtt_ms: Option<f64>,
}

impl Default for ClockSyncEngine {
    fn default() -> Self {
        Self::new(24)
    }
}

impl ClockSyncEngine {
    pub fn new(window_size: usize) -> Self {
        Self {
            window_size: window_size.max(5),
            samples: VecDeque::with_capacity(window_size.max(5)),
            estimate: ClockEstimate::default(),
            last_rtt_ms: None,
        }
    }

    /// Process a 4-timestamp exchange:
    /// - `t0`: client monotonic time when ping was sent
    /// - `t1`: server monotonic time when ping was received
    /// - `t2`: server monotonic time when pong was sent
    /// - `t3`: client monotonic time when pong was received
    pub fn record_pong(
        &mut self,
        t0_client_ms: f64,
        t1_server_ms: f64,
        t2_server_ms: f64,
        t3_client_ms: f64,
    ) -> Option<ClockEstimate> {
        if !t0_client_ms.is_finite()
            || !t1_server_ms.is_finite()
            || !t2_server_ms.is_finite()
            || !t3_client_ms.is_finite()
        {
            return None;
        }
        if t3_client_ms < t0_client_ms {
            return None;
        }

        let server_proc = (t2_server_ms - t1_server_ms).max(0.0);
        let rtt = ((t3_client_ms - t0_client_ms) - server_proc).max(0.0);
        let offset = ((t1_server_ms - t0_client_ms) + (t2_server_ms - t3_client_ms)) * 0.5;
        let client_mid = (t0_client_ms + t3_client_ms) * 0.5;

        // Exponentially smoothed jitter (RFC 3550 style)
        if let Some(prev_rtt) = self.last_rtt_ms {
            let diff = (rtt - prev_rtt).abs();
            self.estimate.jitter_ms += (diff - self.estimate.jitter_ms) / 8.0;
        }
        self.last_rtt_ms = Some(rtt);
        self.estimate.last_rtt_ms = rtt;

        let sample = ClockSample {
            client_mid_ms: client_mid,
            offset_ms: offset,
            rtt_ms: rtt,
        };

        if self.samples.len() >= self.window_size {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
        self.recompute();
        Some(self.estimate)
    }

    fn recompute(&mut self) {
        if self.samples.is_empty() {
            return;
        }

        let mut by_rtt: Vec<ClockSample> = self.samples.iter().copied().collect();
        by_rtt.sort_by(|a, b| a.rtt_ms.total_cmp(&b.rtt_ms));

        let min_rtt = by_rtt[0].rtt_ms;

        // Keep the cleanest ~45% lowest-RTT samples (minimum 3 when available)
        // to reject queueing/bufferbloat spikes while retaining statistical robustness.
        let keep_count = ((by_rtt.len() as f64 * 0.45).ceil() as usize)
            .max(3)
            .min(by_rtt.len());
        let best = &by_rtt[..keep_count];

        let mut offsets: Vec<f64> = best.iter().map(|s| s.offset_ms).collect();
        offsets.sort_by(|a, b| a.total_cmp(b));
        let median_offset = if offsets.len() % 2 == 1 {
            offsets[offsets.len() / 2]
        } else {
            let mid = offsets.len() / 2;
            (offsets[mid - 1] + offsets[mid]) * 0.5
        };

        // Estimate small linear crystal drift only when we span >= 4 seconds with >= 6 clean samples.
        let mut ref_t = best.iter().map(|s| s.client_mid_ms).sum::<f64>() / best.len() as f64;
        let mut drift_slope = 0.0;
        let min_t = best
            .iter()
            .map(|s| s.client_mid_ms)
            .fold(f64::INFINITY, f64::min);
        let max_t = best
            .iter()
            .map(|s| s.client_mid_ms)
            .fold(f64::NEG_INFINITY, f64::max);

        if best.len() >= 6 && (max_t - min_t) >= 4000.0 {
            let mean_x = ref_t;
            let mean_y = best.iter().map(|s| s.offset_ms).sum::<f64>() / best.len() as f64;
            let mut num = 0.0;
            let mut den = 0.0;
            for s in best {
                // Reject extreme offset outliers before regression
                if (s.offset_ms - median_offset).abs() <= (min_rtt * 0.5 + 15.0) {
                    let dx = s.client_mid_ms - mean_x;
                    num += dx * (s.offset_ms - mean_y);
                    den += dx * dx;
                }
            }
            if den > 1e-6 {
                // Clamp physical crystal drift to ±500 ppm (±0.0005)
                drift_slope = (num / den).clamp(-0.0005, 0.0005);
            }
        } else {
            ref_t = self.samples.back().map(|s| s.client_mid_ms).unwrap_or(0.0);
        }

        // Dispersion among the best lowest-RTT offsets (MAD)
        let mut abs_devs: Vec<f64> = best
            .iter()
            .map(|s| (s.offset_ms - median_offset).abs())
            .collect();
        abs_devs.sort_by(|a, b| a.total_cmp(b));
        let mad = abs_devs[abs_devs.len() / 2];

        // Smooth sudden jumps slightly once locked (unless huge jump > 100ms, e.g. tab sleep)
        let smoothed_offset = if self.estimate.sample_count >= 5 {
            let projected_prev = self.estimate.offset_ms
                + self.estimate.drift_slope * (ref_t - self.estimate.ref_client_ms);
            let delta = median_offset - projected_prev;
            if delta.abs() > 100.0 {
                median_offset
            } else {
                projected_prev + delta * 0.35
            }
        } else {
            median_offset
        };

        self.estimate.offset_ms = smoothed_offset;
        self.estimate.drift_slope = drift_slope;
        self.estimate.ref_client_ms = ref_t;
        self.estimate.min_rtt_ms = min_rtt;
        self.estimate.uncertainty_ms = (min_rtt * 0.5 + mad).max(0.5);
        self.estimate.sample_count = self.samples.len();
    }

    /// Convert a local monotonic timestamp (`performance.now()`) to authoritative server ms.
    pub fn client_to_server_ms(&self, client_now_ms: f64) -> f64 {
        let dt = client_now_ms - self.estimate.ref_client_ms;
        client_now_ms + self.estimate.offset_ms + self.estimate.drift_slope * dt
    }

    /// Convert an authoritative server timestamp to local monotonic clock (`performance.now()`).
    pub fn server_to_client_ms(&self, server_target_ms: f64) -> f64 {
        // Approximate inverse (accurate to sub-microsecond for |drift_slope| <= 5e-4)
        let approx_client = server_target_ms - self.estimate.offset_ms;
        let dt = approx_client - self.estimate.ref_client_ms;
        server_target_ms - (self.estimate.offset_ms + self.estimate.drift_slope * dt)
    }

    pub fn is_locked(&self) -> bool {
        self.estimate.sample_count >= 4
    }

    pub fn estimate(&self) -> ClockEstimate {
        self.estimate
    }

    pub fn reset(&mut self) {
        self.samples.clear();
        self.estimate = ClockEstimate::default();
        self.last_rtt_ms = None;
    }
}
