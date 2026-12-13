use crate::protocol::{PlaybackTimeline, SyncStatus, TimelineEvent};

/// Configuration for the 3-zone PLL/PID synchronization controller.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SyncControllerConfig {
    /// Inside `±deadband_ms`, leave playback rate untouched (`base_rate`).
    pub deadband_ms: f64,
    /// Above `hard_seek_ms`, perform an immediate predictive seek instead of warping speed.
    pub hard_seek_ms: f64,
    /// Proportional gain (rate delta per ms of error). E.g. 0.00025 -> 100ms error => ±2.5% speed.
    pub kp: f64,
    /// Maximum relative speed warp (e.g. 0.05 -> 0.95x to 1.05x).
    pub max_warp_fraction: f64,
    /// Minimum cooldown between consecutive hard seeks (ms) to prevent seek thrashing.
    pub seek_cooldown_ms: f64,
}

impl Default for SyncControllerConfig {
    fn default() -> Self {
        Self {
            deadband_ms: 15.0,
            hard_seek_ms: 280.0,
            kp: 0.00055,
            max_warp_fraction: 0.075,
            seek_cooldown_ms: 900.0,
        }
    }
}

/// Command returned by the WASM sync controller on each animation/telemetry frame.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SyncAction {
    /// Do nothing; keep current state.
    None,
    /// Pause playback and optionally align playhead to `target_media_ms`.
    PauseAt {
        target_media_ms: f64,
        should_seek: bool,
    },
    /// Wait until a scheduled future `start_client_ms` before calling `play()`.
    WaitForScheduledStart {
        target_media_ms: f64,
        wait_ms: f64,
        should_seek: bool,
    },
    /// Ensure video is playing with smooth micro-adjusted `playback_rate`.
    PlayWithRate {
        playback_rate: f64,
        drift_ms: f64,
        status: SyncStatus,
    },
    /// Perform an immediate predictive seek to `seek_to_media_ms`.
    HardSeek {
        seek_to_media_ms: f64,
        drift_ms: f64,
        resume_playing: bool,
    },
}

/// Stateful 3-zone PLL media synchronization controller with personal A/V & voice-call offset
/// compensation and adaptive browser seek-latency estimation.
#[derive(Debug, Clone)]
pub struct MediaSyncController {
    pub config: SyncControllerConfig,
    /// User-configurable offset (ms) to compensate Bluetooth headsets, TV HDMI lag, or voice-call delay.
    /// Positive `personal_offset_ms` advances local playback so the user hears/sees the moment earlier
    /// (compensating output lag like Bluetooth headphones!).
    pub personal_offset_ms: f64,
    /// Measured browser WebAudio output latency (for display/suggestion).
    pub audio_output_latency_ms: f64,
    /// Adaptive EMA of how long `<video>.currentTime = X` takes to settle on this device.
    pub estimated_seek_latency_ms: f64,
    last_seek_client_ms: f64,
    last_drift_ms: f64,
    last_rate: f64,
    last_status: SyncStatus,
    warping_active: bool,
    /// Client timestamp when a low-readyState or frozen-playhead stall began.
    stall_started_client_ms: Option<f64>,
    /// Last observed `(actual_media_ms, client_now_ms)` where playhead meaningfully moved.
    last_progress_media_ms: f64,
    last_progress_client_ms: f64,
    /// Client timestamp & baseline |drift| when persistent Zone-2 drift started (to detect non-convergence).
    persistent_drift_since_ms: Option<f64>,
    persistent_drift_baseline_ms: f64,
}

impl Default for MediaSyncController {
    fn default() -> Self {
        Self::new(SyncControllerConfig::default())
    }
}

impl MediaSyncController {
    pub fn new(config: SyncControllerConfig) -> Self {
        Self {
            config,
            personal_offset_ms: 0.0,
            audio_output_latency_ms: 0.0,
            estimated_seek_latency_ms: 65.0,
            last_seek_client_ms: -10_000.0,
            last_drift_ms: 0.0,
            last_rate: 1.0,
            last_status: SyncStatus::Calibrating,
            warping_active: false,
            stall_started_client_ms: None,
            last_progress_media_ms: -1.0,
            last_progress_client_ms: -10_000.0,
            persistent_drift_since_ms: None,
            persistent_drift_baseline_ms: 0.0,
        }
    }

    /// Clear transient stall / drift-escalation timers (e.g. after manual Re-sync or media reload).
    pub fn reset_recovery_timers(&mut self, client_now_ms: f64) {
        self.stall_started_client_ms = None;
        self.persistent_drift_since_ms = None;
        self.persistent_drift_baseline_ms = 0.0;
        self.last_progress_media_ms = -1.0;
        self.last_progress_client_ms = client_now_ms;
        self.warping_active = false;
    }

    /// Mark that a manual Re-sync seek was just issued so cooldown prevents double-seeking.
    pub fn mark_manual_resync(&mut self, client_now_ms: f64) {
        self.last_seek_client_ms = client_now_ms;
        self.reset_recovery_timers(client_now_ms);
    }

    /// Record how long an actual seek took (`seeked_at - seek_requested_at`) so future
    /// predictive seeks land right on target!
    pub fn record_seek_duration(&mut self, duration_ms: f64) {
        if duration_ms.is_finite() && (5.0..=1500.0).contains(&duration_ms) {
            self.estimated_seek_latency_ms =
                self.estimated_seek_latency_ms * 0.7 + duration_ms * 0.3;
        }
    }

    /// Compute the exact target media position (in ms) for this user at `server_now_ms`,
    /// including their personal audio/Bluetooth/voice-call compensation offset.
    pub fn target_media_ms(&self, timeline: &PlaybackTimeline, server_now_ms: f64) -> f64 {
        let base = timeline.expected_media_ms(server_now_ms);
        if timeline.is_playing && !timeline.waiting_barrier {
            (base + self.personal_offset_ms * timeline.playback_rate).max(0.0)
        } else {
            (base + self.personal_offset_ms).max(0.0)
        }
    }

    /// Evaluate the current `<video>` element state against the authoritative timeline.
    pub fn evaluate(
        &mut self,
        timeline: &PlaybackTimeline,
        server_now_ms: f64,
        client_now_ms: f64,
        actual_media_ms: f64,
        video_paused: bool,
        video_ready_state: u16,
        clock_locked: bool,
    ) -> SyncAction {
        self.evaluate_with_seeking(
            timeline,
            server_now_ms,
            client_now_ms,
            actual_media_ms,
            video_paused,
            video_ready_state,
            false,
            clock_locked,
        )
    }

    /// Full evaluation including whether `<video>.seeking` is currently true, with automatic
    /// stall recovery (both `readyState < 2` deadlocks and zombie frozen-playhead stalls)
    /// plus persistent-drift escalation so a player stutter NEVER leaves video desynced!
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_with_seeking(
        &mut self,
        timeline: &PlaybackTimeline,
        server_now_ms: f64,
        client_now_ms: f64,
        actual_media_ms: f64,
        video_paused: bool,
        video_ready_state: u16,
        video_seeking: bool,
        clock_locked: bool,
    ) -> SyncAction {
        // Case 1: Paused or waiting at pre-buffer barrier.
        // IMPORTANT: Pausing NEVER waits for NTP clock lock so Host pauses take effect instantaneously!
        if !timeline.is_playing || timeline.waiting_barrier {
            self.stall_started_client_ms = None;
            self.persistent_drift_since_ms = None;
            self.last_progress_media_ms = actual_media_ms;
            self.last_progress_client_ms = client_now_ms;
            self.warping_active = false;

            let target = self.target_media_ms(timeline, server_now_ms);
            let drift = actual_media_ms - target;
            self.last_drift_ms = drift;
            self.last_rate = timeline.playback_rate;
            self.last_status = if timeline.waiting_barrier {
                SyncStatus::Buffering
            } else if !clock_locked {
                SyncStatus::Calibrating
            } else if drift.abs() <= self.config.deadband_ms {
                SyncStatus::Locked
            } else {
                SyncStatus::Seeking
            };

            let should_seek =
                drift.abs() > 40.0 && (client_now_ms - self.last_seek_client_ms) >= 350.0;
            if should_seek {
                self.last_seek_client_ms = client_now_ms;
            }
            if !video_paused || should_seek {
                return SyncAction::PauseAt {
                    target_media_ms: target,
                    should_seek,
                };
            }
            return SyncAction::None;
        }

        if !clock_locked {
            self.last_status = SyncStatus::Calibrating;
            return SyncAction::None;
        }

        // Case 2: Scheduled future simultaneous start!
        let effective_start_server_ms = timeline.anchor_server_ms - self.personal_offset_ms;
        let wait_ms = effective_start_server_ms - server_now_ms;
        if wait_ms > 8.0 {
            self.stall_started_client_ms = None;
            self.persistent_drift_since_ms = None;
            let target = timeline.anchor_media_ms.max(0.0);
            let drift = actual_media_ms - target;
            self.last_drift_ms = drift;
            self.last_rate = timeline.playback_rate;
            self.last_status = SyncStatus::Buffering;

            let should_seek =
                drift.abs() > 40.0 && (client_now_ms - self.last_seek_client_ms) >= 350.0;
            if should_seek {
                self.last_seek_client_ms = client_now_ms;
            }
            return SyncAction::WaitForScheduledStart {
                target_media_ms: target,
                wait_ms,
                should_seek,
            };
        }

        // Case 3: Actively playing — compute signed drift (positive = ahead, negative = behind)
        let target_ms = self.target_media_ms(timeline, server_now_ms);
        let drift_ms = actual_media_ms - target_ms;
        let abs_drift = drift_ms.abs();
        self.last_drift_ms = drift_ms;

        // Track real playhead progress to detect zombie decoder/HLS freezes where readyState >= 2
        // and !paused, yet currentTime has stopped advancing!
        if self.last_progress_media_ms < 0.0
            || (actual_media_ms - self.last_progress_media_ms).abs() >= 15.0
        {
            self.last_progress_media_ms = actual_media_ms;
            self.last_progress_client_ms = client_now_ms;
        }
        let frozen_for_ms = if video_paused {
            0.0
        } else {
            (client_now_ms - self.last_progress_client_ms).max(0.0)
        };

        // Guard in-flight seeks: never abort a seek that is still decoding (< 2400ms);
        // if a seek is genuinely wedged for >= 2400ms, issue a fresh recovery HardSeek!
        if video_seeking {
            let seek_age_ms = client_now_ms - self.last_seek_client_ms;
            if seek_age_ms < 2400.0 {
                self.last_status = SyncStatus::Seeking;
                self.last_rate = timeline.playback_rate;
                return SyncAction::PlayWithRate {
                    playback_rate: timeline.playback_rate,
                    drift_ms,
                    status: SyncStatus::Seeking,
                };
            }
            // Wedged seek recovery
            self.last_seek_client_ms = client_now_ms;
            self.stall_started_client_ms = None;
            self.persistent_drift_since_ms = None;
            self.last_progress_client_ms = client_now_ms;
            self.last_rate = timeline.playback_rate;
            self.last_status = SyncStatus::Seeking;
            let lead = self.estimated_seek_latency_ms * timeline.playback_rate;
            return SyncAction::HardSeek {
                seek_to_media_ms: (target_ms + lead).max(0.0),
                drift_ms,
                resume_playing: true,
            };
        }

        // Stall / freeze detection (covers BOTH `readyState < 2` deadlocks AND zombie playhead freezes!)
        let is_stalled = video_ready_state < 2 || frozen_for_ms >= 1000.0;
        if is_stalled {
            let started = *self.stall_started_client_ms.get_or_insert(client_now_ms);
            let stalled_dur = client_now_ms - started;
            let cooldown_ok = (client_now_ms - self.last_seek_client_ms) >= self.config.seek_cooldown_ms;

            // Escape stuck stall automatically once it lasts >= 1000ms with drift (or >= 2000ms regardless)
            let should_escape = cooldown_ok
                && video_ready_state >= 1
                && ((stalled_dur >= 1000.0 && abs_drift > self.config.hard_seek_ms)
                    || (frozen_for_ms >= 1200.0 && abs_drift > 120.0)
                    || stalled_dur >= 2000.0);

            if should_escape {
                self.last_seek_client_ms = client_now_ms;
                self.stall_started_client_ms = None;
                self.persistent_drift_since_ms = None;
                self.last_progress_client_ms = client_now_ms;
                self.last_rate = timeline.playback_rate;
                self.last_status = SyncStatus::Seeking;
                let lead = self.estimated_seek_latency_ms * timeline.playback_rate;
                return SyncAction::HardSeek {
                    seek_to_media_ms: (target_ms + lead).max(0.0),
                    drift_ms,
                    resume_playing: true,
                };
            }

            self.last_status = SyncStatus::Buffering;
            self.last_rate = timeline.playback_rate;
            return SyncAction::PlayWithRate {
                playback_rate: timeline.playback_rate,
                drift_ms,
                status: SyncStatus::Buffering,
            };
        } else {
            self.stall_started_client_ms = None;
        }

        // Persistent-drift escalation guard: if drift stays stuck > 90ms in Zone 2 without
        // actually converging (e.g., after a stutter/keyframe snap or ignored playbackRate),
        // escalate automatically to HardSeek instead of leaving the user desynced!
        let mut escalate_hard_seek = false;
        if abs_drift > 90.0 {
            match self.persistent_drift_since_ms {
                None => {
                    self.persistent_drift_since_ms = Some(client_now_ms);
                    self.persistent_drift_baseline_ms = abs_drift;
                }
                Some(since) => {
                    let elapsed = client_now_ms - since;
                    // If drift dropped significantly, refresh baseline so healthy smooth convergence finishes untouched
                    if abs_drift + 40.0 < self.persistent_drift_baseline_ms {
                        self.persistent_drift_baseline_ms = abs_drift;
                        self.persistent_drift_since_ms = Some(client_now_ms);
                    } else if elapsed >= 1800.0 {
                        escalate_hard_seek = true;
                    }
                }
            }
        } else {
            self.persistent_drift_since_ms = None;
            self.persistent_drift_baseline_ms = 0.0;
        }

        // Zone 3: Hard predictive seek (immediate on large drift OR escalated on non-converging drift)
        if abs_drift > self.config.hard_seek_ms || escalate_hard_seek {
            if (client_now_ms - self.last_seek_client_ms) >= self.config.seek_cooldown_ms {
                self.last_seek_client_ms = client_now_ms;
                self.persistent_drift_since_ms = None;
                self.persistent_drift_baseline_ms = 0.0;
                self.last_progress_client_ms = client_now_ms;
                self.last_rate = timeline.playback_rate;
                self.last_status = SyncStatus::Seeking;
                let lead = self.estimated_seek_latency_ms * timeline.playback_rate;
                return SyncAction::HardSeek {
                    seek_to_media_ms: (target_ms + lead).max(0.0),
                    drift_ms,
                    resume_playing: true,
                };
            } else {
                // While on seek cooldown, apply maximum smooth warp to start closing the gap
                let sign = if drift_ms > 0.0 { -1.0 } else { 1.0 };
                let warped =
                    timeline.playback_rate * (1.0 + sign * self.config.max_warp_fraction);
                let quantized = (warped * 200.0).round() / 200.0;
                self.last_rate = quantized;
                self.last_status = SyncStatus::Desynced;
                return SyncAction::PlayWithRate {
                    playback_rate: quantized,
                    drift_ms,
                    status: SyncStatus::Desynced,
                };
            }
        }

        // Zone 1: Hysteresis Deadband — stay locked inside ±deadband_ms; once warping,
        // glide cleanly all the way down to ±4ms so drift centers near 0ms instead of parking at ±15ms.
        let inner_lock_ms = (self.config.deadband_ms * 0.28).clamp(3.0, 6.0);
        if abs_drift <= inner_lock_ms || (!self.warping_active && abs_drift <= self.config.deadband_ms) {
            self.warping_active = false;
            self.last_rate = timeline.playback_rate;
            self.last_status = SyncStatus::Locked;
            return SyncAction::PlayWithRate {
                playback_rate: timeline.playback_rate,
                drift_ms,
                status: SyncStatus::Locked,
            };
        }
        self.warping_active = true;

        // Zone 2: Smooth Proportional PLL Micro-Warp (pitch-preserved, quantized to 0.005x steps
        // so browser audio resamplers never thrash on frame-level currentTime jitter!)
        let correction = (abs_drift * self.config.kp)
            .max(0.015)
            .min(self.config.max_warp_fraction);
        let factor = if drift_ms > 0.0 {
            1.0 - correction
        } else {
            1.0 + correction
        };
        let raw_rate = (timeline.playback_rate * factor).clamp(0.5, 2.0);
        let playback_rate = (raw_rate * 200.0).round() / 200.0;
        self.last_rate = playback_rate;
        self.last_status = SyncStatus::MicroWarp;

        SyncAction::PlayWithRate {
            playback_rate,
            drift_ms,
            status: SyncStatus::MicroWarp,
        }
    }

    pub fn last_drift_ms(&self) -> f64 {
        self.last_drift_ms
    }

    pub fn last_rate(&self) -> f64 {
        self.last_rate
    }

    pub fn last_status(&self) -> SyncStatus {
        self.last_status
    }

    /// Update telemetry fields when synchronized by an external player (e.g. YouTube IFrame API).
    pub fn record_external_sync(&mut self, drift_ms: f64, rate: f64, status: SyncStatus) {
        self.last_drift_ms = drift_ms;
        self.last_rate = rate;
        self.last_status = status;
    }
}

/// Evaluate the room's playback timeline at a delayed past timestamp (`server_now_ms - delay_ms`)
/// for Streamer Mode viewers watching a Twitch/YouTube Live broadcast with `delay_ms` latency.
///
/// Returns `(effective_timeline, optional_wait_until_live_reaches_start_ms)`.
/// When the Streamer pauses or seeks, viewers keep playing through the buffered past until their
/// delayed clock catches up to that exact event — matching the Streamer's reaction on stream!
pub fn evaluate_delayed_timeline(
    history: &[TimelineEvent],
    current: &PlaybackTimeline,
    server_now_ms: f64,
    delay_ms: f64,
) -> (PlaybackTimeline, Option<f64>) {
    if !delay_ms.is_finite() || delay_ms <= 50.0 {
        return (current.clone(), None);
    }
    let eff_now = server_now_ms - delay_ms;

    // Find the most recent timeline transition at or before `eff_now`
    if let Some(ev) = history.iter().rev().find(|e| e.server_ms <= eff_now) {
        return (
            PlaybackTimeline {
                seq: ev.seq,
                is_playing: ev.is_playing,
                anchor_media_ms: ev.anchor_media_ms,
                anchor_server_ms: ev.server_ms,
                playback_rate: ev.playback_rate,
                waiting_barrier: false,
            },
            None,
        );
    }

    // Streamer started less than `delay_ms` ago: hold viewer paused until `eff_now` reaches first event
    if let Some(first) = history.first() {
        let wait_ms = if first.is_playing {
            Some((first.server_ms - eff_now).max(0.0))
        } else {
            None
        };
        return (
            PlaybackTimeline {
                seq: first.seq,
                is_playing: false,
                anchor_media_ms: first.anchor_media_ms.max(0.0),
                anchor_server_ms: eff_now,
                playback_rate: first.playback_rate,
                waiting_barrier: false,
            },
            wait_ms,
        );
    }

    // Fallback when history is empty
    let delayed_media = current.expected_media_ms(eff_now);
    let wait_ms = if current.is_playing && eff_now < current.anchor_server_ms {
        Some((current.anchor_server_ms - eff_now).max(0.0))
    } else {
        None
    };
    (
        PlaybackTimeline {
            seq: current.seq,
            is_playing: current.is_playing && wait_ms.is_none(),
            anchor_media_ms: delayed_media,
            anchor_server_ms: eff_now,
            playback_rate: current.playback_rate,
            waiting_barrier: false,
        },
        wait_ms,
    )
}

/// Compute robust outlier-resistant median live delay (ms) across all viewers who clicked the sync button.
pub fn compute_median_delay_ms(samples: &[f64]) -> Option<f64> {
    let mut valid: Vec<f64> = samples
        .iter()
        .copied()
        .filter(|v| v.is_finite() && *v >= 0.0 && *v <= 600_000.0)
        .collect();
    if valid.is_empty() {
        return None;
    }
    valid.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let mid = valid.len() / 2;
    if valid.len() % 2 == 1 {
        Some(valid[mid])
    } else {
        Some((valid[mid - 1] + valid[mid]) * 0.5)
    }
}
