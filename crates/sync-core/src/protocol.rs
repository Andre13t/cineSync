use serde::{Deserialize, Serialize};

/// Role of a participant inside a room.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerRole {
    Host,
    Guest,
}

/// How the media is being delivered to room participants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaSourceMode {
    /// Host streams the local media file directly over HTTP Range requests.
    HostStream,
    /// Host remuxes/transcodes the media via ffmpeg for full browser compatibility (e.g. MKV with AC3/DTS).
    HostFfmpegCompat,
    /// Every participant loads their own local copy of the file (0 bandwidth, verified via fingerprint).
    LocalFileSync,
    /// Built-in deterministic audiovisual calibration pattern (no media file required).
    CalibrationPattern,
    /// Synchronized official YouTube IFrame Player (0 bandwidth from Host).
    YouTube,
    /// Remote HTTP video (Google Drive public link or direct .mp4/.mkv/.webm URL) proxied with 2 MiB Range chunks.
    RemoteProxy,
}

/// High-level synchronization quality badge for a peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncStatus {
    Calibrating,
    Locked,
    MicroWarp,
    Seeking,
    Buffering,
    Desynced,
}

/// Detected container and codec details from pure-Rust binary inspection.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct MediaInspection {
    pub container: String,
    pub mime_type: String,
    pub video_codecs: Vec<String>,
    pub audio_codecs: Vec<String>,
    pub subtitle_tracks: Vec<String>,
    pub chrome_native_likely: bool,
    pub firefox_native_likely: bool,
    pub needs_audio_transcode: bool,
    pub notes: Vec<String>,
}

/// Subtitle track attached to the room.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SubtitleTrackInfo {
    pub id: String,
    pub label: String,
    pub url: String,
}

/// Active media descriptor shared with everyone in the room.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MediaDescriptor {
    pub title: String,
    pub file_name: String,
    pub file_size: u64,
    pub fingerprint: String,
    pub mode: MediaSourceMode,
    pub stream_url: Option<String>,
    pub compat_stream_url: Option<String>,
    /// External provider identifier (e.g. 11-char YouTube video ID or Google Drive file ID).
    #[serde(default)]
    pub external_id: Option<String>,
    /// Original share URL pasted by the Host (for display/reference).
    #[serde(default)]
    pub source_url: Option<String>,
    pub duration_ms: Option<f64>,
    pub inspection: MediaInspection,
    pub subtitles: Vec<SubtitleTrackInfo>,
    pub ffmpeg_available: bool,
}

/// Authoritative playback timeline anchored to the server's monotonic clock.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PlaybackTimeline {
    pub seq: u64,
    pub is_playing: bool,
    /// Media position (in ms) at `anchor_server_ms`.
    pub anchor_media_ms: f64,
    /// Server monotonic clock timestamp (ms) when media is/was at `anchor_media_ms`.
    /// When scheduled in the future (`anchor_server_ms > server_now`), clients wait until
    /// that exact server timestamp to start simultaneously!
    pub anchor_server_ms: f64,
    pub playback_rate: f64,
    /// Whether the room is waiting at a pre-buffer barrier before starting.
    pub waiting_barrier: bool,
}

impl Default for PlaybackTimeline {
    fn default() -> Self {
        Self {
            seq: 0,
            is_playing: false,
            anchor_media_ms: 0.0,
            anchor_server_ms: 0.0,
            playback_rate: 1.0,
            waiting_barrier: false,
        }
    }
}

impl PlaybackTimeline {
    /// Expected media position (in ms) at a given authoritative `server_now_ms`.
    pub fn expected_media_ms(&self, server_now_ms: f64) -> f64 {
        if !self.is_playing || self.waiting_barrier {
            return self.anchor_media_ms.max(0.0);
        }
        let elapsed = server_now_ms - self.anchor_server_ms;
        if elapsed <= 0.0 {
            self.anchor_media_ms.max(0.0)
        } else {
            (self.anchor_media_ms + elapsed * self.playback_rate).max(0.0)
        }
    }
}

/// Telemetry snapshot reported periodically by each peer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PeerTelemetry {
    pub peer_id: String,
    pub name: String,
    pub role: PeerRole,
    pub rtt_ms: f64,
    pub jitter_ms: f64,
    pub clock_uncertainty_ms: f64,
    pub drift_ms: f64,
    pub playback_rate: f64,
    pub personal_offset_ms: f64,
    pub audio_output_latency_ms: f64,
    pub buffered_ahead_ms: f64,
    /// Percentage of the full media file cached by the continuous background preloader (0..=100).
    #[serde(default)]
    pub download_progress_pct: f32,
    /// True once 100% of the media is available locally (local file or finished background prefetch).
    #[serde(default)]
    pub fully_cached: bool,
    pub status: SyncStatus,
    pub local_file_matched: Option<bool>,
    pub ready_seq: u64,
}

/// Room permissions and playback policies.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RoomSettings {
    pub guests_can_control: bool,
    pub auto_pause_on_buffer: bool,
    pub barrier_timeout_ms: u64,
    pub deadband_ms: f64,
    /// Minimum seconds of video buffered ahead in ALL peers before releasing streaming play barrier.
    #[serde(default = "default_min_buffer_secs")]
    pub min_buffer_secs: f64,
}

fn default_min_buffer_secs() -> f64 {
    15.0
}

impl Default for RoomSettings {
    fn default() -> Self {
        Self {
            guests_can_control: false,
            auto_pause_on_buffer: true,
            barrier_timeout_ms: 45_000,
            deadband_ms: 15.0,
            min_buffer_secs: 15.0,
        }
    }
}

/// Active state of the periodic audiovisual sync pulse (metronome for voice calls).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SyncPulseState {
    pub active: bool,
    pub epoch_server_ms: f64,
    pub interval_ms: f64,
    pub tone_hz: f64,
    pub total_beats: u32,
}

/// Individual reaction submission during a synchronized reaction test.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReactionSubmission {
    pub peer_id: String,
    pub peer_name: String,
    pub round: u32,
    /// Reaction time relative to stimulus fire time (ms).
    pub reaction_ms: f64,
    /// Server timestamp when the user pressed/clapped.
    pub pressed_server_ms: f64,
    /// User's active personal audio/call compensation offset at test time.
    pub personal_offset_ms: f64,
    /// User's clock uncertainty at test time.
    pub clock_uncertainty_ms: f64,
    /// Whether this came from keyboard/button ("manual") or mic clap detector ("acoustic").
    pub source: String,
}

/// Live or completed reaction test session state.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ReactionTestState {
    pub test_id: u64,
    pub active: bool,
    pub round: u32,
    pub total_rounds: u32,
    /// Exact authoritative server timestamp when the audiovisual stimulus fires.
    pub stimulus_server_ms: f64,
    pub submissions: Vec<ReactionSubmission>,
}

/// Acoustic pulse measurement reported by a client's mic detector during Sync Pulse.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AcousticPulseReport {
    pub peer_id: String,
    pub peer_name: String,
    pub beat_index: u32,
    /// Measured offset relative to the exact scheduled beat timestamp (ms).
    /// Positive means heard/clapped after beat; negative means early.
    pub offset_ms: f64,
    pub peak_level: f32,
}

/// Summary of an automated multi-peer sync stress test.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct StressTestReport {
    pub test_id: u64,
    pub phase: String,
    pub completed: bool,
    pub passed: bool,
    pub max_clock_uncertainty_ms: f64,
    pub max_peer_drift_ms: f64,
    pub max_inter_peer_spread_ms: f64,
    pub notes: Vec<String>,
}

/// Chat / reaction event message.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ChatMessage {
    pub id: u64,
    pub peer_id: String,
    pub sender: String,
    pub text: String,
    pub server_ms: f64,
    pub media_ms: Option<f64>,
}

/// Full room state snapshot sent upon joining and after major updates.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct RoomSnapshot {
    pub room_id: String,
    pub room_name: String,
    pub server_now_ms: f64,
    pub media: Option<MediaDescriptor>,
    pub timeline: PlaybackTimeline,
    pub settings: RoomSettings,
    pub peers: Vec<PeerTelemetry>,
    pub pulse: Option<SyncPulseState>,
    pub reaction_test: Option<ReactionTestState>,
    pub acoustic_reports: Vec<AcousticPulseReport>,
    pub stress_report: Option<StressTestReport>,
    pub chat: Vec<ChatMessage>,
}

/// Messages sent from WASM client -> Rust server over WebSocket.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    /// Authenticate / join a room.
    Join {
        room_id: String,
        name: String,
        host_token: Option<String>,
        password: Option<String>,
    },
    /// High-precision NTP-like clock ping (`t0` is client monotonic ms).
    ClockPing {
        seq: u64,
        t0_client_ms: f64,
    },
    /// Play request (triggers pre-buffer barrier + future scheduled start).
    RequestPlay {
        media_ms: f64,
        playback_rate: Option<f64>,
    },
    /// Pause request at a specific media timestamp.
    RequestPause {
        media_ms: f64,
    },
    /// Seek request (triggers barrier re-sync if playing).
    RequestSeek {
        media_ms: f64,
        resume_playing: bool,
    },
    /// Change playback speed.
    RequestRate {
        playback_rate: f64,
    },
    /// Signal that this client finished seeking/buffering for `seq`.
    PeerReady {
        seq: u64,
        buffered_ahead_ms: f64,
    },
    /// Host overrides the pre-buffer wait and starts playback immediately for everyone.
    ForceReleaseBarrier,
    /// Signal that this client stalled while buffering.
    PeerBuffering {
        media_ms: f64,
    },
    /// Periodic sync & latency telemetry report.
    Telemetry {
        rtt_ms: f64,
        jitter_ms: f64,
        clock_uncertainty_ms: f64,
        drift_ms: f64,
        playback_rate: f64,
        personal_offset_ms: f64,
        audio_output_latency_ms: f64,
        buffered_ahead_ms: f64,
        #[serde(default)]
        download_progress_pct: f32,
        #[serde(default)]
        fully_cached: bool,
        status: SyncStatus,
        local_file_matched: Option<bool>,
    },
    /// Update room settings (host only).
    UpdateSettings {
        settings: RoomSettings,
    },
    /// Start or stop the synchronized audiovisual pulse test for voice-call calibration.
    SetSyncPulse {
        active: bool,
        interval_ms: Option<f64>,
        tone_hz: Option<f64>,
        total_beats: Option<u32>,
    },
    /// Report an acoustic mic clap/beep offset measured by WASM during Sync Pulse.
    ReportAcousticPulse {
        beat_index: u32,
        offset_ms: f64,
        peak_level: f32,
    },
    /// Start a synchronized multi-round Reaction Test for voice-call participants.
    StartReactionTest {
        total_rounds: u32,
    },
    /// Advance to next round of Reaction Test (or trigger immediately).
    NextReactionRound,
    /// Stop active Reaction Test.
    StopReactionTest,
    /// Submit this participant's reaction timestamp.
    SubmitReaction {
        test_id: u64,
        round: u32,
        pressed_server_ms: f64,
        personal_offset_ms: f64,
        clock_uncertainty_ms: f64,
        source: String,
    },
    /// Trigger automated end-to-end Sync Stress Test (host only).
    StartStressTest,
    /// Send a chat message or quick reaction emoji.
    SendChat {
        text: String,
        media_ms: Option<f64>,
    },
    /// Notify server that host selected local-file-only sync mode with client-inspected metadata.
    SetLocalSyncMedia {
        title: String,
        file_name: String,
        file_size: u64,
        fingerprint: String,
        duration_ms: Option<f64>,
        inspection: MediaInspection,
    },
    /// Switch to built-in calibration pattern mode.
    SetCalibrationMedia,
}

/// Messages sent from Rust server -> WASM client over WebSocket.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    /// Immediate NTP-like clock pong with server receive/send timestamps.
    ClockPong {
        seq: u64,
        t0_client_ms: f64,
        t1_server_ms: f64,
        t2_server_ms: f64,
    },
    /// Confirmation of joining + full room snapshot.
    Joined {
        peer_id: String,
        role: PeerRole,
        snapshot: RoomSnapshot,
    },
    /// Error message (wrong password, room missing, unauthorized action).
    Error {
        message: String,
    },
    /// Authoritative timeline update (Prepare barrier, Scheduled Start, Pause, Seek).
    TimelineUpdate {
        timeline: PlaybackTimeline,
        reason: String,
        server_now_ms: f64,
    },
    /// Media changed for the room.
    MediaUpdated {
        media: Option<MediaDescriptor>,
        timeline: PlaybackTimeline,
    },
    /// Room settings changed.
    SettingsUpdated {
        settings: RoomSettings,
    },
    /// Updated roster & telemetry of all connected peers.
    PeersUpdated {
        peers: Vec<PeerTelemetry>,
        server_now_ms: f64,
    },
    /// Synchronized audiovisual pulse state changed.
    SyncPulseUpdated {
        pulse: Option<SyncPulseState>,
        server_now_ms: f64,
    },
    /// Acoustic clap/beep measurement from a peer.
    AcousticPulseBroadcast {
        report: AcousticPulseReport,
    },
    /// Reaction test state update (new round scheduled or new submission arrived).
    ReactionTestUpdated {
        test: Option<ReactionTestState>,
        server_now_ms: f64,
    },
    /// Automated sync stress-test instruction (e.g., inject synthetic drift to prove PLL recovery).
    StressTestCommand {
        test_id: u64,
        action: String,
        inject_drift_ms: Option<f64>,
    },
    /// Automated sync stress-test status/final report.
    StressTestUpdated {
        report: StressTestReport,
    },
    /// Chat message broadcast.
    ChatBroadcast {
        message: ChatMessage,
    },
}
