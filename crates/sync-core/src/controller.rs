use crate::protocol::{PlaybackTimeline, SyncStatus};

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
            hard_seek_ms: 350.0,
            kp: 0.00048,
            max_warp_fraction: 0.055,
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
        }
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
        // Case 1: Paused or waiting at pre-buffer barrier.
        // IMPORTANT: Pausing NEVER waits for NTP clock lock so Host pauses take effect instantaneously!
        if !timeline.is_playing || timeline.waiting_barrier {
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
        // Note: positive `personal_offset_ms` means this client starts slightly earlier
        // so its delayed audio output (e.g. Bluetooth) hits the user's ears simultaneously!
        let effective_start_server_ms = timeline.anchor_server_ms - self.personal_offset_ms;
        let wait_ms = effective_start_server_ms - server_now_ms;
        if wait_ms > 8.0 {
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
        self.last_drift_ms = drift_ms;

        // If the video doesn't even have current data yet, mark buffering
        if video_ready_state < 2 {
            self.last_status = SyncStatus::Buffering;
            return SyncAction::PlayWithRate {
                playback_rate: timeline.playback_rate,
                drift_ms,
                status: SyncStatus::Buffering,
            };
        }

        let abs_drift = drift_ms.abs();

        // Zone 3: Hard predictive seek
        if abs_drift > self.config.hard_seek_ms {
            if (client_now_ms - self.last_seek_client_ms) >= self.config.seek_cooldown_ms {
                self.last_seek_client_ms = client_now_ms;
                self.last_rate = timeline.playback_rate;
                self.last_status = SyncStatus::Seeking;
                // Predict where the timeline will be once the browser finishes decoding the seek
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
                self.last_rate = warped;
                self.last_status = SyncStatus::Desynced;
                return SyncAction::PlayWithRate {
                    playback_rate: warped,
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

        // Zone 2: Smooth Proportional PLL Micro-Warp (pitch-preserved, zero glitch!)
        // Minimum 1.0% nudge just outside deadband avoids slow asymptotic crawl near ±15ms.
        let correction = (abs_drift * self.config.kp)
            .max(0.010)
            .min(self.config.max_warp_fraction);
        let factor = if drift_ms > 0.0 {
            1.0 - correction
        } else {
            1.0 + correction
        };
        let playback_rate = (timeline.playback_rate * factor).clamp(0.5, 2.0);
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
