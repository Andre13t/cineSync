use crate::protocol::{AcousticPulseReport, ReactionSubmission};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Per-participant summary computed across a multi-round reaction sync test.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PeerReactionSummary {
    pub peer_id: String,
    pub peer_name: String,
    pub rounds_completed: usize,
    pub mean_reaction_ms: f64,
    pub median_reaction_ms: f64,
    pub std_dev_ms: f64,
    pub avg_clock_uncertainty_ms: f64,
    pub current_personal_offset_ms: f64,
    /// Relative delay compared to the room's reference median (ms).
    /// Positive means this participant consistently reacted later (possible audio/Bluetooth lag).
    pub relative_lag_ms: f64,
    /// Suggested adjustment to add to `personal_offset_ms` if the lag looks systematic.
    pub suggested_offset_delta_ms: f64,
}

/// Overall room evaluation for voice-call reaction synchronization.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReactionSyncAnalysis {
    pub peer_summaries: Vec<PeerReactionSummary>,
    /// Difference between fastest and slowest peer's median reaction (ms).
    pub inter_peer_spread_ms: f64,
    /// Worst clock uncertainty among participating peers (ms).
    pub max_clock_uncertainty_ms: f64,
    /// Verdict badge: "EXCELENTE", "BOM", or "AJUSTE RECOMENDADO".
    pub verdict: String,
    pub explanation: String,
}

/// Analyze reaction test submissions across participants to check whether reactions
/// are tightly aligned on a voice call (and detect systematic Bluetooth/output lag!).
pub fn analyze_reaction_submissions(submissions: &[ReactionSubmission]) -> ReactionSyncAnalysis {
    if submissions.is_empty() {
        return ReactionSyncAnalysis {
            peer_summaries: Vec::new(),
            inter_peer_spread_ms: 0.0,
            max_clock_uncertainty_ms: 0.0,
            verdict: "AGUARDANDO".into(),
            explanation: "Inicie um teste de reação para medir o alinhamento da chamada.".into(),
        };
    }

    let mut grouped: BTreeMap<String, Vec<&ReactionSubmission>> = BTreeMap::new();
    for s in submissions {
        grouped.entry(s.peer_id.clone()).or_default().push(s);
    }

    let mut summaries = Vec::with_capacity(grouped.len());
    let mut max_unc: f64 = 0.0;

    for (peer_id, list) in grouped {
        let mut rts: Vec<f64> = list.iter().map(|s| s.reaction_ms).collect();
        rts.sort_by(|a, b| a.total_cmp(b));
        let n = rts.len() as f64;
        let mean = rts.iter().sum::<f64>() / n;
        let median = if rts.len() % 2 == 1 {
            rts[rts.len() / 2]
        } else {
            let m = rts.len() / 2;
            (rts[m - 1] + rts[m]) * 0.5
        };
        let var = rts.iter().map(|x| (x - mean).powi(2)).sum::<f64>() / n;
        let std_dev = var.sqrt();
        let avg_unc = list.iter().map(|s| s.clock_uncertainty_ms).sum::<f64>() / n;
        max_unc = max_unc.max(avg_unc);

        let last = list.last().unwrap();
        summaries.push(PeerReactionSummary {
            peer_id,
            peer_name: last.peer_name.clone(),
            rounds_completed: list.len(),
            mean_reaction_ms: mean,
            median_reaction_ms: median,
            std_dev_ms: std_dev,
            avg_clock_uncertainty_ms: avg_unc,
            current_personal_offset_ms: last.personal_offset_ms,
            relative_lag_ms: 0.0,
            suggested_offset_delta_ms: 0.0,
        });
    }

    // Room baseline median (using median of peer medians so one slow outlier doesn't skew everyone)
    let mut medians: Vec<f64> = summaries.iter().map(|s| s.median_reaction_ms).collect();
    medians.sort_by(|a, b| a.total_cmp(b));
    let baseline = if medians.len() % 2 == 1 {
        medians[medians.len() / 2]
    } else {
        let m = medians.len() / 2;
        (medians[m - 1] + medians[m]) * 0.5
    };

    let min_med = medians.first().copied().unwrap_or(0.0);
    let max_med = medians.last().copied().unwrap_or(0.0);
    let spread = max_med - min_med;

    for s in &mut summaries {
        s.relative_lag_ms = s.median_reaction_ms - baseline;
        // Only suggest an offset change when a peer has >= 2 rounds and systematic lag > 45ms
        if s.rounds_completed >= 2 && s.relative_lag_ms.abs() > 45.0 {
            // Positive lag -> advance this peer's playback by roughly the systematic lag
            s.suggested_offset_delta_ms = (s.relative_lag_ms * 0.85).clamp(-350.0, 350.0);
        }
    }

    let (verdict, explanation) = if summaries.len() < 2 {
        (
            "SOLO".into(),
            format!(
                "Sua mediana foi {:.0} ms (relógio ±{:.1} ms). Convide alguém na sala para comparar a reação em chamada!",
                baseline, max_unc
            ),
        )
    } else if spread <= 45.0 && max_unc <= 20.0 {
        (
            "EXCELENTE".into(),
            format!(
                "Reações alinhadas em {:.0} ms entre participantes (incerteza de relógio ±{:.1} ms). Ideal para chamada de voz!",
                spread, max_unc
            ),
        )
    } else if spread <= 95.0 && max_unc <= 35.0 {
        (
            "BOM".into(),
            format!(
                "Diferença de {:.0} ms entre reações. Dentro da variação humana normal; se notar eco/atraso de fone Bluetooth, ajuste o slider de compensação.",
                spread
            ),
        )
    } else {
        (
            "AJUSTE RECOMENDADO".into(),
            format!(
                "Diferença de {:.0} ms detectada entre participantes! Verifique fone Bluetooth ou atraso de áudio e aplique a compensação sugerida.",
                spread
            ),
        )
    };

    ReactionSyncAnalysis {
        peer_summaries: summaries,
        inter_peer_spread_ms: spread,
        max_clock_uncertainty_ms: max_unc,
        verdict,
        explanation,
    }
}

/// Pure-Rust WASM acoustic onset/clap detector for calibrating voice-call & speaker latency.
///
/// Tracks an exponentially smoothed background noise floor (RMS) and triggers when a sharp
/// transient peak (clap, snap, spoken "JÁ!", or speaker beep) exceeds both an absolute floor
/// and a dynamic ratio above ambient noise, subject to a refractory cooldown.
#[derive(Debug, Clone)]
pub struct AcousticClapDetector {
    noise_floor_rms: f32,
    threshold_ratio: f32,
    min_peak: f32,
    refractory_ms: f64,
    last_trigger_ms: f64,
}

impl Default for AcousticClapDetector {
    fn default() -> Self {
        Self::new(3.8, 0.14, 350.0)
    }
}

impl AcousticClapDetector {
    pub fn new(threshold_ratio: f32, min_peak: f32, refractory_ms: f64) -> Self {
        Self {
            noise_floor_rms: 0.015,
            threshold_ratio,
            min_peak,
            refractory_ms,
            last_trigger_ms: -10_000.0,
        }
    }

    /// Inspect a frame of time-domain normalized PCM samples `[-1.0, 1.0]`.
    /// Returns `Some(peak_amplitude)` if a crisp acoustic transient occurred!
    pub fn process_pcm_frame(&mut self, samples: &[f32], now_ms: f64) -> Option<f32> {
        if samples.is_empty() {
            return None;
        }
        let mut sum_sq = 0.0_f32;
        let mut peak = 0.0_f32;
        for &s in samples {
            let a = s.abs();
            if a > peak {
                peak = a;
            }
            sum_sq += s * s;
        }
        let rms = (sum_sq / samples.len() as f32).sqrt();

        let in_refractory = (now_ms - self.last_trigger_ms) < self.refractory_ms;
        let dynamic_thresh = (self.noise_floor_rms * self.threshold_ratio).max(self.min_peak);

        let triggered = !in_refractory && peak >= dynamic_thresh;
        if triggered {
            self.last_trigger_ms = now_ms;
        } else {
            // Adapt background floor slowly when not triggering
            self.noise_floor_rms = (self.noise_floor_rms * 0.94 + rms * 0.06).clamp(0.004, 0.25);
        }

        if triggered {
            Some(peak)
        } else {
            None
        }
    }

    pub fn noise_floor(&self) -> f32 {
        self.noise_floor_rms
    }
}

/// Given a periodic pulse schedule `(epoch_server_ms, interval_ms)` and an event timestamp
/// `event_server_ms`, return `(nearest_beat_index, signed_offset_ms)`.
pub fn nearest_pulse_offset(
    epoch_server_ms: f64,
    interval_ms: f64,
    event_server_ms: f64,
) -> (u32, f64) {
    if interval_ms <= 0.0 {
        return (0, 0.0);
    }
    let raw_index = ((event_server_ms - epoch_server_ms) / interval_ms).round();
    let beat_idx = raw_index.max(0.0) as u32;
    let beat_time = epoch_server_ms + (beat_idx as f64) * interval_ms;
    (beat_idx, event_server_ms - beat_time)
}

/// Summarize acoustic pulse reports across peers to estimate average output/voice-call offset.
pub fn summarize_acoustic_reports(reports: &[AcousticPulseReport]) -> BTreeMap<String, f64> {
    let mut grouped: BTreeMap<String, Vec<f64>> = BTreeMap::new();
    for r in reports {
        grouped
            .entry(r.peer_name.clone())
            .or_default()
            .push(r.offset_ms);
    }
    let mut out = BTreeMap::new();
    for (name, mut vals) in grouped {
        vals.sort_by(|a, b| a.total_cmp(b));
        let med = if vals.len() % 2 == 1 {
            vals[vals.len() / 2]
        } else {
            let m = vals.len() / 2;
            (vals[m - 1] + vals[m]) * 0.5
        };
        out.insert(name, med);
    }
    out
}
