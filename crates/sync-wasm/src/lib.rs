mod audio_lab;
mod dom;
mod hls_bridge;
mod prefetch;
mod telemetry;
mod ui;
mod yt;

use audio_lab::AudioLab;
use js_sys::Reflect;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;
use sync_core::{
    compute_media_fingerprint, evaluate_delayed_timeline, inspect_media_slices,
    nearest_pulse_offset, parse_live_embed_url, AcousticPulseReport, ChatMessage, ClientMessage,
    ClockSyncEngine, LiveMarkerState, MediaDescriptor, MediaSourceMode, MediaSyncController,
    PeerRole, PeerTelemetry, PlaybackTimeline, ReactionTestState, RoomMode, RoomSettings,
    ServerMessage, StressTestReport, SyncAction, SyncPulseState, SyncStatus, TimelineEvent,
};
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{spawn_local, JsFuture};
use web_sys::{
    DragEvent, Event, File, FormData, HtmlTrackElement, KeyboardEvent, MessageEvent, Request,
    RequestInit, RequestMode, Response, Url, UrlSearchParams, WebSocket,
};

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
struct TunnelStatusDto {
    active: bool,
    provider: Option<String>,
    public_url: Option<String>,
    status_text: String,
    cloudflared_available: bool,
    ssh_available: bool,
}

#[allow(dead_code)]
#[derive(Debug, Clone, Deserialize)]
struct ServerInfoDto {
    local_url: String,
    lan_urls: Vec<String>,
    public_url: Option<String>,
    default_media_dir: String,
    ffmpeg_available: bool,
    is_local_request: bool,
    tunnel_status: Option<TunnelStatusDto>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct CreateRoomResp {
    room_id: String,
    host_token: String,
    room_name: String,
}

#[derive(Debug, Deserialize)]
struct RoomInfoResp {
    room_id: String,
    room_name: String,
    peer_count: usize,
    has_password: bool,
    media_title: Option<String>,
    #[serde(default)]
    room_mode: RoomMode,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
struct FsEntryDto {
    name: String,
    path: String,
    is_dir: bool,
    size: u64,
    is_media: bool,
    is_subtitle: bool,
}

#[derive(Debug, Deserialize)]
struct BrowseResp {
    current_path: String,
    parent_path: Option<String>,
    entries: Vec<FsEntryDto>,
}

struct ClientApp {
    ws: Option<WebSocket>,
    clock: ClockSyncEngine,
    controller: MediaSyncController,
    audio_lab: AudioLab,
    drift_history: VecDeque<f64>,

    server_info: Option<ServerInfoDto>,
    custom_public_url: Option<String>,

    room_id: String,
    room_name: String,
    peer_id: String,
    nick: String,
    role: PeerRole,
    host_token: Option<String>,
    password: Option<String>,

    media: Option<MediaDescriptor>,
    use_compat_stream: bool,
    timeline: PlaybackTimeline,
    settings: RoomSettings,
    peers: Vec<PeerTelemetry>,
    pulse: Option<SyncPulseState>,
    reaction_test: Option<ReactionTestState>,
    acoustic_reports: Vec<AcousticPulseReport>,
    stress_report: Option<StressTestReport>,
    chat: Vec<ChatMessage>,

    // Local file sync & Guided Visual File Assistant state
    local_file_matched: Option<bool>,
    local_object_url: Option<String>,
    local_file_fingerprint: Option<String>,
    using_local_override: bool,
    file_assistant_open: bool,
    fa_host_mode_upload: bool,
    pending_local_choice: Option<(String, String, u64, String, bool)>,
    user_ready: bool,

    // Video playback error & autoplay recovery state
    autoplay_blocked: bool,
    last_play_attempt_client_ms: f64,
    video_error_visible: bool,
    audio_only_warned_src: String,
    pending_blob_restore: Option<(f64, f64, bool)>,

    // Built-in WASM calibration pattern virtual playback clock
    calib_media_ms: f64,
    calib_playing: bool,
    calib_rate: f64,
    calib_last_client_ms: f64,
    calib_last_beep_sec: i64,

    // Sync pulse & reaction test runtime trackers
    last_pulse_beat_played: Option<u32>,
    flash_until_client_ms: f64,
    reaction_beeped_round: Option<(u64, u32)>,
    reaction_submitted_round: Option<(u64, u32)>,
    last_acoustic_send_ms: f64,

    // Video & protocol timers
    seek_requested_at_ms: Option<f64>,
    last_rate_set_client_ms: f64,
    yt_last_seek_client_ms: f64,
    user_scrubbing: bool,
    last_ready_sent_seq: u64,
    barrier_entered_client_ms: f64,
    barrier_best_buffered_ms: f64,
    barrier_last_growth_client_ms: f64,
    last_tick_client_ms: f64,
    ping_seq: u64,
    last_ping_client_ms: f64,
    last_telemetry_client_ms: f64,
    last_ui_update_ms: f64,

    // Host disk browser state
    current_fs_dir: String,
    current_fs_parent: Option<String>,

    // Pure player popout mode (`?view=player`) & Smart TV mode (`/tv` or `?view=tv`)
    player_only: bool,
    tv_mode: bool,
    last_mouse_move_client_ms: f64,

    // Subtitle sync (Host-controlled room offset + individual local track choice)
    subtitle_offset_ms: f64,
    selected_subtitle_idx: i32,

    // WebSocket resilience (mobile Wi-Fi/4G handoff & sleep recovery)
    intentional_leave: bool,
    reconnect_attempts: u32,

    // Streamer Mode (Twitch / YouTube Live) & Delegated Media Provider
    room_mode: RoomMode,
    streamer_live_url: Option<String>,
    live_embed_open: bool,
    media_provider_peer_id: Option<String>,
    media_provider_token: Option<String>,
    live_marker: Option<LiveMarkerState>,
    last_clicked_marker_id: u64,
    personal_live_delay_ms: f64,
    viewer_delay_nudge_ms: f64,
    follow_group_delay: bool,
    timeline_history: Vec<TimelineEvent>,
}

impl Default for ClientApp {
    fn default() -> Self {
        let saved_offset = dom::storage_get("cinesync_personal_offset")
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);
        let mut controller = MediaSyncController::default();
        controller.personal_offset_ms = saved_offset.clamp(-500.0, 500.0);

        let custom_public_url = dom::storage_get("cinesync_public_url").filter(|s| !s.is_empty());

        Self {
            ws: None,
            clock: ClockSyncEngine::default(),
            controller,
            audio_lab: AudioLab::default(),
            drift_history: VecDeque::with_capacity(180),
            server_info: None,
            custom_public_url,
            room_id: String::new(),
            room_name: String::new(),
            peer_id: String::new(),
            nick: String::new(),
            role: PeerRole::Guest,
            host_token: None,
            password: None,
            media: None,
            use_compat_stream: false,
            timeline: PlaybackTimeline::default(),
            settings: RoomSettings::default(),
            peers: Vec::new(),
            pulse: None,
            reaction_test: None,
            acoustic_reports: Vec::new(),
            stress_report: None,
            chat: Vec::new(),
            local_file_matched: None,
            local_object_url: None,
            local_file_fingerprint: None,
            using_local_override: false,
            file_assistant_open: false,
            fa_host_mode_upload: true,
            pending_local_choice: None,
            user_ready: false,
            autoplay_blocked: false,
            last_play_attempt_client_ms: -10_000.0,
            video_error_visible: false,
            audio_only_warned_src: String::new(),
            pending_blob_restore: None,
            calib_media_ms: 0.0,
            calib_playing: false,
            calib_rate: 1.0,
            calib_last_client_ms: 0.0,
            calib_last_beep_sec: -1,
            last_pulse_beat_played: None,
            flash_until_client_ms: 0.0,
            reaction_beeped_round: None,
            reaction_submitted_round: None,
            last_acoustic_send_ms: -10_000.0,
            seek_requested_at_ms: None,
            last_rate_set_client_ms: -10_000.0,
            yt_last_seek_client_ms: -10_000.0,
            user_scrubbing: false,
            last_ready_sent_seq: 0,
            barrier_entered_client_ms: 0.0,
            barrier_best_buffered_ms: 0.0,
            barrier_last_growth_client_ms: 0.0,
            last_tick_client_ms: 0.0,
            ping_seq: 0,
            last_ping_client_ms: 0.0,
            last_telemetry_client_ms: 0.0,
            last_ui_update_ms: 0.0,
            current_fs_dir: String::new(),
            current_fs_parent: None,
            player_only: false,
            tv_mode: false,
            last_mouse_move_client_ms: 0.0,
            subtitle_offset_ms: 0.0,
            selected_subtitle_idx: -2, // -2 = not yet initialized (restore from localStorage)
            intentional_leave: false,
            reconnect_attempts: 0,
            room_mode: RoomMode::VoiceCall,
            streamer_live_url: None,
            live_embed_open: false,
            media_provider_peer_id: None,
            media_provider_token: None,
            live_marker: None,
            last_clicked_marker_id: 0,
            personal_live_delay_ms: 0.0,
            viewer_delay_nudge_ms: 0.0,
            follow_group_delay: true,
            timeline_history: Vec::new(),
        }
    }
}

impl ClientApp {
    fn send_ws(&self, msg: &ClientMessage) {
        if let Some(ref ws) = self.ws {
            if ws.ready_state() == WebSocket::OPEN {
                if let Ok(json) = serde_json::to_string(msg) {
                    let _ = ws.send_with_str(&json);
                }
            }
        }
    }

    fn is_calibration_mode(&self) -> bool {
        self.media
            .as_ref()
            .map(|m| m.mode == MediaSourceMode::CalibrationPattern)
            .unwrap_or(false)
    }

    fn is_youtube_mode(&self) -> bool {
        self.media
            .as_ref()
            .map(|m| m.mode == MediaSourceMode::YouTube)
            .unwrap_or(false)
    }

    fn is_streaming_mode(&self) -> bool {
        self.media
            .as_ref()
            .map(|m| {
                matches!(
                    m.mode,
                    MediaSourceMode::HostStream
                        | MediaSourceMode::HostFfmpegCompat
                        | MediaSourceMode::RemoteProxy
                )
            })
            .unwrap_or(false)
    }

    fn current_media_ms(&self) -> f64 {
        if self.is_calibration_mode() {
            return self.calib_media_ms;
        }
        if self.is_youtube_mode() {
            return yt::current_time_ms();
        }
        dom::video_el()
            .map(|v| {
                let t = v.current_time();
                if t.is_finite() { t * 1000.0 } else { 0.0 }
            })
            .unwrap_or(0.0)
    }

    fn current_duration_ms(&self) -> f64 {
        if self.is_calibration_mode() {
            return 600_000.0;
        }
        if self.is_youtube_mode() {
            return yt::duration_ms();
        }
        dom::video_el()
            .map(|v| {
                let d = v.duration();
                if d.is_finite() && d > 0.0 {
                    d * 1000.0
                } else {
                    self.media
                        .as_ref()
                        .and_then(|m| m.duration_ms)
                        .unwrap_or(0.0)
                }
            })
            .unwrap_or(0.0)
    }

    fn native_buffered_ahead_ms(&self) -> f64 {
        if self.is_calibration_mode() {
            return 30_000.0;
        }
        if self.is_youtube_mode() {
            return yt::buffered_ahead_ms();
        }
        let Some(v) = dom::video_el() else {
            return 0.0;
        };
        let cur = v.current_time();
        let buf = v.buffered();
        for i in 0..buf.length() {
            if let (Ok(s), Ok(e)) = (buf.start(i), buf.end(i)) {
                if cur >= s - 0.1 && cur <= e + 0.1 {
                    return ((e - cur) * 1000.0).max(0.0);
                }
            }
        }
        0.0
    }

    fn download_progress_and_cached(&self) -> (f32, bool) {
        if self.is_calibration_mode() {
            return (100.0, true);
        }
        if self.using_local_override && self.local_object_url.is_some() {
            return (100.0, true);
        }
        if let Some(ref m) = self.media {
            if m.mode == MediaSourceMode::LocalFileSync
                && self.local_object_url.is_some()
                && self.local_file_matched.is_some()
            {
                return (100.0, true);
            }
        }
        if prefetch::is_completed() {
            return (100.0, true);
        }
        let tot = prefetch::total_bytes();
        if tot > 0.0 {
            let pct = ((prefetch::downloaded_bytes() / tot) * 100.0).clamp(0.0, 100.0) as f32;
            return (pct, false);
        }
        // Fallback for HLS Universal or very large files (>3 GiB / mobile): report true % buffered on <video>
        if self.is_streaming_mode() {
            let dur = self.current_duration_ms();
            if dur > 1000.0 {
                let mut max_end_ms = 0.0_f64;
                if let Some(v) = dom::video_el() {
                    let buf = v.buffered();
                    for i in 0..buf.length() {
                        if let Ok(e) = buf.end(i) {
                            if e.is_finite() {
                                max_end_ms = max_end_ms.max(e * 1000.0);
                            }
                        }
                    }
                }
                if max_end_ms > 0.0 {
                    let pct = ((max_end_ms / dur) * 100.0).clamp(0.0, 100.0) as f32;
                    return (pct, pct >= 99.5);
                }
            }
        }
        (0.0, false)
    }

    /// Effective buffered duration ahead (ms), combining native `<video>.buffered` and
    /// continuous background full-file preloading so the sidebar shows the true time loaded
    /// even past the 15s minimum (e.g., `10m 24s`, `1h 12m`).
    fn buffered_ahead_ms(&self) -> f64 {
        let native = self.native_buffered_ahead_ms();
        if self.using_local_override && self.local_object_url.is_some() {
            let dur = self.current_duration_ms();
            let cur = self.current_media_ms();
            if dur > 0.0 {
                return native.max((dur - cur).max(0.0));
            }
        }
        if !self.is_streaming_mode() {
            if let Some(ref m) = self.media {
                if m.mode == MediaSourceMode::LocalFileSync && self.local_object_url.is_some() {
                    let dur = self.current_duration_ms();
                    let cur = self.current_media_ms();
                    if dur > 0.0 {
                        return native.max((dur - cur).max(0.0));
                    }
                }
            }
            return native;
        }
        let dur = self.current_duration_ms();
        let cur = self.current_media_ms();
        if dur <= 0.0 {
            return native;
        }
        if prefetch::is_completed() {
            return native.max((dur - cur).max(0.0));
        }
        let tot = prefetch::total_bytes();
        let dl = prefetch::downloaded_bytes();
        if tot > 0.0 && dl > 0.0 {
            let prefetched_pos_ms = (dl / tot) * dur;
            let ahead = (prefetched_pos_ms - cur).max(0.0);
            return native.max(ahead);
        }
        native
    }

    fn can_control(&self) -> bool {
        self.role == PeerRole::Host || self.settings.guests_can_control
    }

    fn media_auth_token(&self) -> Option<String> {
        self.host_token
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| self.media_provider_token.clone().filter(|s| !s.is_empty()))
    }

    fn can_supply_media(&self) -> bool {
        self.role == PeerRole::Host || self.media_provider_token.is_some()
    }

    /// Active live broadcast delay (ms) applied to a Viewer in Streamer Mode.
    /// Streamer (Host) always runs at 0ms; Viewers run delayed to match the live reaction!
    fn active_viewer_live_delay_ms(&self) -> f64 {
        if self.room_mode != RoomMode::Streamer || self.role == PeerRole::Host {
            return 0.0;
        }
        let base = if self.follow_group_delay {
            self.live_marker
                .as_ref()
                .and_then(|m| m.consensus_delay_ms)
                .unwrap_or(self.personal_live_delay_ms)
        } else {
            self.personal_live_delay_ms
        };
        (base + self.viewer_delay_nudge_ms).clamp(0.0, 600_000.0)
    }

    fn record_timeline_event(&mut self, tl: &PlaybackTimeline) {
        if tl.waiting_barrier {
            return;
        }
        if self
            .timeline_history
            .last()
            .map(|e| e.seq == tl.seq)
            .unwrap_or(false)
        {
            return;
        }
        if self.timeline_history.len() >= 250 {
            self.timeline_history.remove(0);
        }
        self.timeline_history.push(TimelineEvent {
            seq: tl.seq,
            server_ms: tl.anchor_server_ms,
            is_playing: tl.is_playing,
            anchor_media_ms: tl.anchor_media_ms,
            playback_rate: tl.playback_rate,
        });
    }
}

type SharedApp = Rc<RefCell<ClientApp>>;

#[wasm_bindgen(start)]
pub fn start() -> Result<(), JsValue> {
    let app: SharedApp = Rc::new(RefCell::new(ClientApp::default()));

    // Restore saved personal offset and continuous prefetch toggle to UI
    {
        let off = app.borrow().controller.personal_offset_ms;
        dom::set_input_val("offset-slider", &(off as i32).to_string());
        dom::set_text("personal-offset-badge", &format!("{:+.0} ms", off));
        if let Some(ref pub_url) = app.borrow().custom_public_url {
            dom::set_input_val("custom-public-url", pub_url);
        }
        let prefetch_on = dom::storage_get("cinesync_full_prefetch")
            .map(|v| v != "0")
            .unwrap_or(true);
        let effective_prefetch = prefetch_on && !hls_bridge::is_low_memory();
        if let Some(chk) = dom::input_el("chk-full-prefetch") {
            chk.set_checked(effective_prefetch);
            if hls_bridge::is_low_memory() {
                chk.set_disabled(true);
            }
        }
        prefetch::set_enabled(effective_prefetch);

        // Adapt audio controls for iOS (WebKit ignores programmatic video.volume)
        if hls_bridge::is_ios() {
            dom::set_hidden("volume-wrap", true);
            dom::set_hidden("btn-mute-toggle", false);
        }
        dom::set_text("btn-tv-offset", &format!("Áudio TV: {:+.0}ms", off));
    }

    wire_all_events(app.clone());
    bootstrap_initial_data(app.clone());
    start_raf_loop(app);
    Ok(())
}

fn bootstrap_initial_data(app: SharedApp) {
    // Load server info (LAN IPs, ffmpeg availability, localhost check)
    let app_info = app.clone();
    spawn_local(async move {
        if let Ok(info) = dom::fetch_json::<ServerInfoDto>("/api/server-info").await {
            // Update lobby banner
            let mut lines = Vec::new();
            if !info.lan_urls.is_empty() {
                lines.push(format!("Rede local (Wi-Fi): <code>{}</code>", dom::escape_html(&info.lan_urls[0])));
            }
            if let Some(ref pu) = info.public_url {
                lines.push(format!("URL Pública: <code>{}</code>", dom::escape_html(pu)));
            }
            lines.push(if info.ffmpeg_available {
                "FFmpeg Remux: <strong>Disponível</strong>".into()
            } else {
                "Modo HTTP Range Direto: <strong>Ativo</strong>".into()
            });
            dom::set_html("server-endpoints-banner", &lines.join(" &nbsp;•&nbsp; "));
            dom::set_hidden("server-endpoints-banner", false);

            let port = dom::window().location().port().unwrap_or_else(|_| "3000".into());
            let port_str = if port.is_empty() { "3000" } else { &port };
            dom::set_text(
                "tunnel-cmd-hint",
                &format!(".\\tools\\cloudflared.exe tunnel --url http://127.0.0.1:{}", port_str),
            );

            if let Some(ref ts) = info.tunnel_status {
                apply_tunnel_status_ui(&app_info, ts, false);
            }

            {
                let mut st = app_info.borrow_mut();
                st.current_fs_dir = info.default_media_dir.clone();
                if let Some(ref pu) = info.public_url {
                    st.custom_public_url = Some(pu.clone());
                }
                st.server_info = Some(info);
            }
            refresh_invite_link_options(&app_info);
        }
    });

    // Check if opened via Smart TV mode (`/tv` or `?view=tv`), invite link (`/?room=CODE`), or Pure Player (`&view=player`)
    let pathname = dom::window()
        .location()
        .pathname()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let search = dom::window().location().search().unwrap_or_default();
    if let Ok(params) = UrlSearchParams::new_with_str(&search) {
        let view_param = params.get("view").unwrap_or_default().to_ascii_lowercase();
        let is_tv_view = pathname == "/tv" || view_param == "tv";
        let is_player_view = view_param == "player" || is_tv_view;

        if is_tv_view && params.get("room").filter(|s| !s.trim().is_empty()).is_none() {
            {
                let mut st = app.borrow_mut();
                st.tv_mode = true;
                st.player_only = true;
            }
            if let Some(body) = dom::document().body() {
                let _ = body.class_list().add_1("tv-mode");
            }
            dom::set_hidden("lobby-view", true);
            dom::set_hidden("room-view", true);
            dom::set_hidden("tv-join-view", false);
            load_tv_active_rooms(app.clone());
            return;
        }

        if let Some(room_code) = params.get("room") {
            let code = room_code.trim().to_ascii_uppercase();
            if !code.is_empty() {
                if is_player_view {
                    {
                        let mut st = app.borrow_mut();
                        st.player_only = true;
                        st.tv_mode = is_tv_view;
                        st.last_mouse_move_client_ms = dom::perf_now();
                    }
                    if let Some(body) = dom::document().body() {
                        let _ = body.class_list().add_1("player-only-mode");
                        if is_tv_view {
                            let _ = body.class_list().add_1("tv-mode");
                        }
                    }
                    dom::set_hidden("lobby-view", true);
                    dom::set_hidden("tv-join-view", true);
                    dom::set_hidden("room-view", false);

                    let nick = params
                        .get("nick")
                        .filter(|s| !s.trim().is_empty())
                        .unwrap_or_else(|| if is_tv_view { "Smart TV".into() } else { "Player".into() });

                    // Optional client-local hash handoff (`#ht=<host_token>&pw=<password>`)
                    let mut host_token = dom::session_get(&format!("cinesync_host_token_{}", code));
                    let mut password: Option<String> = None;
                    if let Ok(hash) = dom::window().location().hash() {
                        let trimmed = hash.trim_start_matches('#');
                        if !trimmed.is_empty() {
                            if let Ok(hp) = UrlSearchParams::new_with_str(trimmed) {
                                if let Some(ht) = hp.get("ht").filter(|s| !s.is_empty()) {
                                    dom::session_set(
                                        &format!("cinesync_host_token_{}", code),
                                        &ht,
                                    );
                                    host_token = Some(ht);
                                }
                                if let Some(pw) = hp.get("pw").filter(|s| !s.is_empty()) {
                                    password = Some(pw);
                                }
                            }
                        }
                    }

                    // Strip sensitive hash from address bar immediately
                    if let Ok(hist) = dom::window().history() {
                        let v_mode = if is_tv_view { "tv" } else { "player" };
                        let clean_url = format!(
                            "/?room={}&view={}&nick={}",
                            code,
                            v_mode,
                            js_sys::encode_uri_component(&nick)
                        );
                        let _ = hist.replace_state_with_url(&JsValue::NULL, "", Some(&clean_url));
                    }

                    connect_room(app.clone(), code, nick, host_token, password);
                    return;
                }

                dom::set_input_val("join-room-code", &code);
                spawn_local(async move {
                    let url = format!("/api/rooms/{}", code);
                    match dom::fetch_json::<RoomInfoResp>(&url).await {
                        Ok(info) => {
                            let media_part = info
                                .media_title
                                .map(|t| format!("<br/>Mídia atual: <code>{}</code>", dom::escape_html(&t)))
                                .unwrap_or_default();
                            let pw_part = if info.has_password { " • 🔒 Protegida por senha" } else { "" };
                            let mode_part = if info.room_mode == RoomMode::Streamer {
                                " • 📡 Modo Streamer"
                            } else {
                                ""
                            };
                            dom::set_html(
                                "invite-preview",
                                &format!(
                                    "🎟 Convite para <strong>{}</strong> (<code>{}</code>) — {} pessoa(s) na sala{}{}{}",
                                    dom::escape_html(&info.room_name),
                                    dom::escape_html(&info.room_id),
                                    info.peer_count,
                                    mode_part,
                                    pw_part,
                                    media_part
                                ),
                            );
                            dom::set_hidden("invite-preview", false);
                        }
                        Err(_) => {
                            dom::set_html(
                                "invite-preview",
                                &format!(
                                    "⚠️ A sala <code>{}</code> não está ativa no momento.",
                                    dom::escape_html(&code)
                                ),
                            );
                            dom::set_hidden("invite-preview", false);
                        }
                    }
                });
            }
        }
    }
}

fn refresh_invite_link_options(app: &SharedApp) {
    let Some(sel) = dom::select_el("invite-base-select") else {
        return;
    };
    let origin = dom::window()
        .location()
        .origin()
        .unwrap_or_else(|_| "http://127.0.0.1:3000".into());

    let (room_id, lan_urls, public_url) = {
        let st = app.borrow();
        let lans = st
            .server_info
            .as_ref()
            .map(|i| i.lan_urls.clone())
            .unwrap_or_default();
        (st.room_id.clone(), lans, st.custom_public_url.clone())
    };

    let mut options: Vec<(String, String)> = Vec::new();
    if let Some(pu) = public_url {
        let clean = pu.trim_end_matches('/').to_string();
        if !clean.is_empty() {
            options.push((clean.clone(), format!("Público: {}", clean)));
        }
    }
    for lan in &lan_urls {
        let clean = lan.trim_end_matches('/').to_string();
        if !options.iter().any(|(u, _)| u == &clean) {
            options.push((clean.clone(), format!("Wi-Fi / LAN: {}", clean)));
        }
    }
    let clean_origin = origin.trim_end_matches('/').to_string();
    if !options.iter().any(|(u, _)| u == &clean_origin) {
        options.push((clean_origin.clone(), format!("Atual: {}", clean_origin)));
    }

    let html: String = options
        .iter()
        .map(|(val, label)| {
            format!(
                r#"<option value="{}">{}</option>"#,
                dom::escape_html(val),
                dom::escape_html(label)
            )
        })
        .collect();
    sel.set_inner_html(&html);

    if let Some((first_base, _)) = options.first() {
        sel.set_value(first_base);
        if !room_id.is_empty() {
            dom::set_input_val(
                "invite-link-input",
                &format!("{}/?room={}", first_base, room_id),
            );
        }
    }
}

fn update_invite_link_from_select(app: &SharedApp) {
    let base = dom::select_el("invite-base-select")
        .map(|s| s.value())
        .unwrap_or_default();
    let room_id = app.borrow().room_id.clone();
    if !base.is_empty() && !room_id.is_empty() {
        dom::set_input_val("invite-link-input", &format!("{}/?room={}", base, room_id));
    }
}

fn connect_room(
    app: SharedApp,
    room_id: String,
    nick: String,
    host_token: Option<String>,
    password: Option<String>,
) {
    // Close existing WS if any
    if let Some(old) = app.borrow_mut().ws.take() {
        let _ = old.close();
    }

    let loc = dom::window().location();
    let proto = if loc.protocol().unwrap_or_default() == "https:" {
        "wss:"
    } else {
        "ws:"
    };
    let host = loc.host().unwrap_or_else(|_| "127.0.0.1:3000".into());
    let ws_url = format!("{}//{}/ws", proto, host);

    let ws = match WebSocket::new(&ws_url) {
        Ok(w) => w,
        Err(_) => {
            dom::show_toast("Falha ao abrir conexão WebSocket.", true);
            return;
        }
    };

    {
        let mut st = app.borrow_mut();
        st.intentional_leave = false;
        st.room_id = room_id.trim().to_ascii_uppercase();
        st.nick = nick;
        st.host_token = host_token;
        st.password = password;
        st.clock.reset();
        st.drift_history.clear();
        st.ws = Some(ws.clone());
    }

    // onopen: send Join + immediate clock ping
    let app_open = app.clone();
    let onopen = Closure::wrap(Box::new(move || {
        let now = dom::perf_now();
        let st = app_open.borrow();
        st.send_ws(&ClientMessage::Join {
            room_id: st.room_id.clone(),
            name: st.nick.clone(),
            host_token: st.host_token.clone(),
            password: st.password.clone(),
        });
        st.send_ws(&ClientMessage::ClockPing {
            seq: 1,
            t0_client_ms: now,
        });
    }) as Box<dyn FnMut()>);
    ws.set_onopen(Some(onopen.as_ref().unchecked_ref()));
    onopen.forget();

    // onmessage
    let app_msg = app.clone();
    let onmessage = Closure::wrap(Box::new(move |e: MessageEvent| {
        // Capture high-res t3 BEFORE JSON parsing or RefCell borrowing!
        let t3_client_ms = dom::perf_now();
        let Some(text) = e.data().as_string() else {
            return;
        };
        let Ok(msg) = serde_json::from_str::<ServerMessage>(&text) else {
            return;
        };
        handle_server_message(&app_msg, msg, t3_client_ms);
    }) as Box<dyn FnMut(MessageEvent)>);
    ws.set_onmessage(Some(onmessage.as_ref().unchecked_ref()));
    onmessage.forget();

    // onclose (with automatic exponential backoff reconnect for mobile Wi-Fi/4G handoffs & sleep!)
    let app_close = app.clone();
    let onclose = Closure::wrap(Box::new(move || {
        let retry_info = {
            let mut st = app_close.borrow_mut();
            if st.intentional_leave || st.room_id.is_empty() {
                None
            } else {
                st.reconnect_attempts = st.reconnect_attempts.saturating_add(1);
                if st.reconnect_attempts <= 8 {
                    let delay_ms = (st.reconnect_attempts * 1200).min(6000) as i32;
                    Some((
                        delay_ms,
                        st.reconnect_attempts,
                        st.room_id.clone(),
                        st.nick.clone(),
                        st.host_token.clone(),
                        st.password.clone(),
                    ))
                } else {
                    Some((-1, st.reconnect_attempts, String::new(), String::new(), None, None))
                }
            }
        };
        if let Some((delay_ms, attempt, rid, nick, ht, pw)) = retry_info {
            dom::set_class("sync-status-pill", "sync-pill desynced");
            if delay_ms > 0 {
                dom::set_text(
                    "sync-status-text",
                    &format!("Reconectando ({}/8)...", attempt),
                );
                let app_r = app_close.clone();
                let cb = Closure::once(Box::new(move || {
                    let still_needed = {
                        let st = app_r.borrow();
                        !st.intentional_leave && st.room_id == rid
                    };
                    if still_needed {
                        connect_room(app_r, rid, nick, ht, pw);
                    }
                }) as Box<dyn FnOnce()>);
                let _ = dom::window().set_timeout_with_callback_and_timeout_and_arguments_0(
                    cb.as_ref().unchecked_ref(),
                    delay_ms,
                );
                cb.forget();
            } else {
                dom::set_text("sync-status-text", "Desconectado do servidor");
            }
        }
    }) as Box<dyn FnMut()>);
    ws.set_onclose(Some(onclose.as_ref().unchecked_ref()));
    onclose.forget();
}

fn handle_server_message(app: &SharedApp, msg: ServerMessage, t3_client_ms: f64) {
    match msg {
        ServerMessage::ClockPong {
            t0_client_ms,
            t1_server_ms,
            t2_server_ms,
            ..
        } => {
            let mut st = app.borrow_mut();
            st.clock
                .record_pong(t0_client_ms, t1_server_ms, t2_server_ms, t3_client_ms);
        }

        ServerMessage::Error { message } => {
            dom::show_toast(&message, true);
        }

        ServerMessage::Joined {
            peer_id,
            role,
            snapshot,
        } => {
            let (is_host, is_local_req, fs_dir, room_id, media_clone, peers_clone, chat_clone, acoustic_clone, stress_clone, react_clone) = {
                let mut st = app.borrow_mut();
                st.peer_id = peer_id.clone();
                st.role = role;
                st.room_id = snapshot.room_id.clone();
                st.room_name = snapshot.room_name.clone();
                st.media = snapshot.media.clone();
                st.timeline = snapshot.timeline.clone();
                st.settings = snapshot.settings.clone();
                st.peers = snapshot.peers.clone();
                st.pulse = snapshot.pulse.clone();
                st.reaction_test = snapshot.reaction_test.clone();
                st.acoustic_reports = snapshot.acoustic_reports.clone();
                st.stress_report = snapshot.stress_report.clone();
                st.chat = snapshot.chat.clone();
                st.subtitle_offset_ms = snapshot.subtitle_offset_ms;
                st.room_mode = snapshot.room_mode;
                st.streamer_live_url = snapshot.streamer_live_url.clone();
                st.media_provider_peer_id = snapshot.media_provider_peer_id.clone();
                if role == PeerRole::Host {
                    st.media_provider_token = None;
                }
                st.live_marker = snapshot.live_marker.clone();
                st.timeline_history = snapshot.timeline_history.clone();
                if st.timeline_history.is_empty() {
                    let tl_snap = snapshot.timeline.clone();
                    st.record_timeline_event(&tl_snap);
                }
                st.reconnect_attempts = 0;
                st.calib_media_ms = snapshot.timeline.anchor_media_ms;
                st.calib_last_client_ms = t3_client_ms;

                let is_local = st
                    .server_info
                    .as_ref()
                    .map(|i| i.is_local_request)
                    .unwrap_or(true);
                (
                    role == PeerRole::Host,
                    is_local,
                    st.current_fs_dir.clone(),
                    st.room_id.clone(),
                    st.media.clone(),
                    st.peers.clone(),
                    st.chat.clone(),
                    st.acoustic_reports.clone(),
                    st.stress_report.clone(),
                    st.reaction_test.clone(),
                )
            };

            // Switch Lobby/TV Join -> Room UI
            dom::set_hidden("lobby-view", true);
            dom::set_hidden("tv-join-view", true);
            dom::set_hidden("room-view", false);
            dom::set_text("room-title-badge", &snapshot.room_name);
            dom::set_text("room-code-badge", &room_id);
            if is_host {
                dom::set_class("role-badge", "badge badge-host");
                dom::set_text(
                    "role-badge",
                    if snapshot.room_mode == RoomMode::Streamer {
                        "STREAMER"
                    } else {
                        "HOST"
                    },
                );
            } else {
                dom::set_class("role-badge", "badge badge-guest");
                dom::set_text(
                    "role-badge",
                    if snapshot.room_mode == RoomMode::Streamer {
                        "VIEWER"
                    } else {
                        "CONVIDADO"
                    },
                );
            }

            dom::set_hidden("host-settings-card", !is_host);
            dom::set_hidden("btn-quick-calibration", !is_host);
            update_room_mode_ui(app);
            update_media_panel_visibility(app);
            update_live_marker_ui(app);

            // Sync host settings controls
            if let Some(chk) = dom::input_el("chk-guests-control") {
                chk.set_checked(snapshot.settings.guests_can_control);
            }
            if let Some(chk) = dom::input_el("chk-auto-buffer") {
                chk.set_checked(snapshot.settings.auto_pause_on_buffer);
            }
            if let Some(sel) = dom::select_el("min-buffer-select") {
                sel.set_value(&(snapshot.settings.min_buffer_secs as i32).to_string());
            }

            let is_player_only = app.borrow().player_only;
            // Update URL to /?room=CODE (preserving &view=player when in player-only tab)
            if !is_player_only {
                if let Ok(hist) = dom::window().history() {
                    let _ = hist.replace_state_with_url(
                        &JsValue::NULL,
                        "",
                        Some(&format!("/?room={}", room_id)),
                    );
                }
            }

            refresh_invite_link_options(app);
            apply_media_to_stage(app, media_clone.as_ref());
            render_peers_with_delegation(app, &peers_clone);
            let dur_ms = app.borrow().current_duration_ms();
            ui::render_sidebar_buffers(
                &peers_clone,
                &peer_id,
                snapshot.settings.min_buffer_secs,
                dur_ms,
            );
            ui::render_chat(&chat_clone);
            ui::render_acoustic_reports(&acoustic_clone);
            ui::render_stress_report(stress_clone.as_ref());
            update_reaction_ui(app, react_clone.as_ref());

            if is_host && is_local_req && !is_player_only {
                load_fs_directory(app.clone(), Some(fs_dir));
            }
            if !is_player_only {
                dom::show_toast(&format!("Conectado à sala {}!", room_id), false);
            }
        }

        ServerMessage::TimelineUpdate {
            timeline, reason, ..
        } => {
            let (is_calib, is_yt, is_streaming, peers_snap, min_buf_secs, can_force, personal_off, is_delayed_viewer) = {
                let mut st = app.borrow_mut();
                let new_barrier = timeline.waiting_barrier
                    && (!st.timeline.waiting_barrier || st.timeline.seq != timeline.seq);
                st.timeline = timeline.clone();
                st.record_timeline_event(&timeline);
                st.controller.reset_recovery_timers(t3_client_ms);
                st.controller.config.deadband_ms = st.settings.deadband_ms;
                if new_barrier {
                    st.barrier_entered_client_ms = t3_client_ms;
                    st.barrier_best_buffered_ms = 0.0;
                    st.barrier_last_growth_client_ms = t3_client_ms;
                }
                let delayed_viewer = st.active_viewer_live_delay_ms() > 50.0;
                if st.is_calibration_mode() && !delayed_viewer {
                    if !timeline.is_playing || timeline.waiting_barrier {
                        st.calib_media_ms = timeline.anchor_media_ms;
                        st.calib_playing = false;
                    }
                }
                // If waiting at barrier and in calibration mode, mark ready immediately!
                if timeline.waiting_barrier && st.is_calibration_mode() {
                    st.last_ready_sent_seq = timeline.seq;
                    st.send_ws(&ClientMessage::PeerReady {
                        seq: timeline.seq,
                        buffered_ahead_ms: 30_000.0,
                    });
                }
                (
                    st.is_calibration_mode(),
                    st.is_youtube_mode(),
                    st.is_streaming_mode(),
                    st.peers.clone(),
                    st.settings.min_buffer_secs,
                    st.can_control(),
                    st.controller.personal_offset_ms,
                    delayed_viewer,
                )
            };

            // CRITICAL: Apply Pause / Barrier / Seek IMMEDIATELY inside WebSocket onmessage
            // (EXCEPT for delayed Streamer-mode viewers, whose delayed clock replays the pause later!)
            if (!timeline.is_playing || timeline.waiting_barrier) && !is_delayed_viewer {
                let target_sec = ((timeline.anchor_media_ms + personal_off).max(0.0)) / 1000.0;
                if is_yt {
                    yt::pause();
                    if yt::is_ready() && (yt::current_time_ms() / 1000.0 - target_sec).abs() > 0.15 {
                        yt::seek_to(target_sec);
                    }
                } else if !is_calib {
                    if let Some(v) = dom::video_el() {
                        if !v.paused() {
                            let _ = v.pause();
                        }
                        if v.ready_state() >= 1 && (v.current_time() - target_sec).abs() > 0.04 {
                            v.set_current_time(target_sec);
                        }
                    }
                }
                dom::set_text("btn-play-pause", "▶");
            }

            let show_buf_hud = timeline.waiting_barrier && is_streaming && min_buf_secs > 0.1;
            ui::render_buffer_overlay(
                show_buf_hud,
                &peers_snap,
                min_buf_secs,
                timeline.seq,
                can_force,
            );
            let _ = reason;
        }

        ServerMessage::MediaUpdated { media, timeline } => {
            {
                let mut st = app.borrow_mut();
                let preserve_local_match = media.as_ref().map(|m| {
                    m.mode == MediaSourceMode::LocalFileSync
                        && st.local_object_url.is_some()
                        && st.local_file_fingerprint.as_deref() == Some(m.fingerprint.as_str())
                }).unwrap_or(false);
                st.media = media.clone();
                st.timeline = timeline.clone();
                st.timeline_history.clear();
                st.record_timeline_event(&timeline);
                st.controller.reset_recovery_timers(t3_client_ms);
                st.use_compat_stream = media
                    .as_ref()
                    .map(|m| m.mode == MediaSourceMode::HostFfmpegCompat)
                    .unwrap_or(false);
                st.calib_media_ms = 0.0;
                st.calib_playing = false;
                st.calib_last_beep_sec = -1;
                st.autoplay_blocked = false;
                st.video_error_visible = false;
                st.audio_only_warned_src.clear();
                st.subtitle_offset_ms = 0.0;
                st.using_local_override = false;
                st.user_ready = false;
                if let Some((old_u, _, _, _, _)) = st.pending_local_choice.take() {
                    let _ = Url::revoke_object_url(&old_u);
                }
                if preserve_local_match {
                    st.local_file_matched = Some(true);
                } else {
                    st.local_file_matched = None;
                }
            }
            apply_media_to_stage(app, media.as_ref());
            if let Some(ref m) = media {
                dom::show_toast(&format!("Mídia carregada: {}", m.title), false);
            }
        }

        ServerMessage::SettingsUpdated { settings } => {
            {
                let mut st = app.borrow_mut();
                st.settings = settings.clone();
                st.controller.config.deadband_ms = settings.deadband_ms;
            }
            if let Some(chk) = dom::input_el("chk-guests-control") {
                chk.set_checked(settings.guests_can_control);
            }
            if let Some(chk) = dom::input_el("chk-auto-buffer") {
                chk.set_checked(settings.auto_pause_on_buffer);
            }
            if let Some(sel) = dom::select_el("min-buffer-select") {
                sel.set_value(&(settings.min_buffer_secs as i32).to_string());
            }
            let (peers_c, my_id, dur_ms) = {
                let st = app.borrow();
                (st.peers.clone(), st.peer_id.clone(), st.current_duration_ms())
            };
            ui::render_sidebar_buffers(&peers_c, &my_id, settings.min_buffer_secs, dur_ms);
        }

        ServerMessage::PeersUpdated { peers, .. } => {
            let (my_id, show_buf_hud, min_buf_secs, seq, can_force, dur_ms) = {
                let mut st = app.borrow_mut();
                st.peers = peers.clone();
                if let Some(me) = peers.iter().find(|p| p.peer_id == st.peer_id) {
                    st.user_ready = me.user_ready;
                }
                let show = st.timeline.waiting_barrier
                    && st.is_streaming_mode()
                    && st.settings.min_buffer_secs > 0.1;
                (
                    st.peer_id.clone(),
                    show,
                    st.settings.min_buffer_secs,
                    st.timeline.seq,
                    st.can_control(),
                    st.current_duration_ms(),
                )
            };
            render_peers_with_delegation(app, &peers);
            ui::render_sidebar_buffers(&peers, &my_id, min_buf_secs, dur_ms);
            ui::render_buffer_overlay(show_buf_hud, &peers, min_buf_secs, seq, can_force);
        }

        ServerMessage::SyncPulseUpdated { pulse, .. } => {
            let active = pulse.as_ref().map(|p| p.active).unwrap_or(false);
            {
                let mut st = app.borrow_mut();
                st.pulse = pulse;
                st.last_pulse_beat_played = None;
                if active {
                    st.acoustic_reports.clear();
                }
            }
            dom::set_hidden("btn-start-pulse", active);
            dom::set_hidden("btn-stop-pulse", !active);
            if active {
                dom::set_class("pulse-status-badge", "badge badge-ok");
                dom::set_text("pulse-status-badge", "ATIVO");
                ui::render_acoustic_reports(&[]);
            } else {
                dom::set_class("pulse-status-badge", "badge badge-muted");
                dom::set_text("pulse-status-badge", "PARADO");
                dom::set_class("pulse-orb", "pulse-orb");
                dom::set_text("pulse-orb", "BIP");
            }
        }

        ServerMessage::AcousticPulseBroadcast { report } => {
            let list = {
                let mut st = app.borrow_mut();
                if st.acoustic_reports.len() >= 80 {
                    st.acoustic_reports.remove(0);
                }
                st.acoustic_reports.push(report);
                st.acoustic_reports.clone()
            };
            ui::render_acoustic_reports(&list);
        }

        ServerMessage::ReactionTestUpdated { test, .. } => {
            {
                let mut st = app.borrow_mut();
                st.reaction_test = test.clone();
            }
            update_reaction_ui(app, test.as_ref());
        }

        ServerMessage::StressTestCommand {
            action,
            inject_drift_ms,
            ..
        } => {
            if action == "inject_drift" {
                let delta = inject_drift_ms.unwrap_or(110.0);
                let is_calib = app.borrow().is_calibration_mode();
                if is_calib {
                    let mut st = app.borrow_mut();
                    st.calib_media_ms = (st.calib_media_ms + delta).max(0.0);
                } else if let Some(v) = dom::video_el() {
                    let cur = v.current_time();
                    if cur.is_finite() {
                        v.set_current_time((cur + delta / 1000.0).max(0.0));
                    }
                }
                dom::show_toast(
                    &format!(
                        "Estresse PLL: {:+.0}ms injetado — corrigindo suavemente...",
                        delta
                    ),
                    false,
                );
            }
        }

        ServerMessage::StressTestUpdated { report } => {
            app.borrow_mut().stress_report = Some(report.clone());
            ui::render_stress_report(Some(&report));
        }

        ServerMessage::ChatBroadcast { message } => {
            let list = {
                let mut st = app.borrow_mut();
                if st.chat.len() >= 100 {
                    st.chat.remove(0);
                }
                st.chat.push(message);
                st.chat.clone()
            };
            ui::render_chat(&list);
        }

        ServerMessage::AudioTrackUpdated { media, timeline } => {
            let (peers_snap, min_buf_secs, can_force, active_label) = {
                let mut st = app.borrow_mut();
                let new_barrier = timeline.waiting_barrier;
                st.media = Some(media.clone());
                st.timeline = timeline.clone();
                st.record_timeline_event(&timeline);
                st.controller.reset_recovery_timers(t3_client_ms);
                if new_barrier {
                    st.barrier_entered_client_ms = t3_client_ms;
                    st.barrier_best_buffered_ms = 0.0;
                    st.barrier_last_growth_client_ms = t3_client_ms;
                }
                let lbl = media
                    .audio_tracks
                    .get(media.active_audio_track)
                    .map(|t| t.label.clone())
                    .unwrap_or_else(|| format!("Faixa #{}", media.active_audio_track + 1));
                (
                    st.peers.clone(),
                    st.settings.min_buffer_secs,
                    st.can_control(),
                    lbl,
                )
            };
            apply_media_to_stage(app, Some(&media));
            let show_buf_hud = timeline.waiting_barrier && min_buf_secs > 0.1;
            ui::render_buffer_overlay(
                show_buf_hud,
                &peers_snap,
                min_buf_secs,
                timeline.seq,
                can_force,
            );
            dom::show_toast(&format!("Canal de áudio: {}", active_label), false);
        }

        ServerMessage::SubtitleOffsetUpdated { offset_ms } => {
            let is_host = {
                let mut st = app.borrow_mut();
                st.subtitle_offset_ms = offset_ms;
                st.role == PeerRole::Host
            };
            update_subtitle_offset_ui(app, offset_ms, is_host);
            apply_subtitle_offset_to_video(app, offset_ms);
        }

        ServerMessage::LiveMarkerUpdated { marker } => {
            let (is_fresh_for_viewer, is_host, consensus_opt) = {
                let mut st = app.borrow_mut();
                let prev_id = st.live_marker.as_ref().map(|m| m.marker_id).unwrap_or(0);
                let new_id = marker.as_ref().map(|m| m.marker_id).unwrap_or(0);
                let fresh = new_id > prev_id
                    && marker.as_ref().map(|m| m.sample_count == 0).unwrap_or(false)
                    && st.role != PeerRole::Host;
                let cons = marker.as_ref().and_then(|m| m.consensus_delay_ms);
                st.live_marker = marker;
                (fresh, st.role == PeerRole::Host, cons)
            };
            update_live_marker_ui(app);
            if is_fresh_for_viewer {
                dom::show_toast(
                    "Sinal de Live disparado! Clique em 'OUVI JÁ NA LIVE' assim que ouvir o Streamer.",
                    false,
                );
            } else if !is_host {
                if let Some(c) = consensus_opt {
                    let _ = c;
                }
            }
        }

        ServerMessage::MediaProviderUpdated {
            peer_id,
            peer_name,
            provider_token,
        } => {
            let (is_me_now, my_peers) = {
                let mut st = app.borrow_mut();
                st.media_provider_peer_id = peer_id.clone();
                let is_me = peer_id.as_deref() == Some(st.peer_id.as_str()) && !st.peer_id.is_empty();
                if is_me {
                    st.media_provider_token = provider_token;
                } else {
                    st.media_provider_token = None;
                }
                (is_me, st.peers.clone())
            };
            update_media_panel_visibility(app);
            render_peers_with_delegation(app, &my_peers);
            if is_me_now {
                dom::show_toast(
                    "Você foi autorizado como Fornecedor de Mídia! Pode enviar um arquivo 1x ou colar um link de vídeo.",
                    false,
                );
            } else if let Some(name) = peer_name {
                dom::show_toast(
                    &format!("{} agora pode enviar/streamar o vídeo da sala.", name),
                    false,
                );
            } else {
                dom::show_toast("Permissão de Fornecedor de Mídia revogada.", false);
            }
        }
    }
}

fn render_peers_with_delegation(app: &SharedApp, peers: &[PeerTelemetry]) {
    let (my_id, am_i_host) = {
        let st = app.borrow();
        (st.peer_id.clone(), st.role == PeerRole::Host)
    };
    let app_cb = app.clone();
    ui::render_peers(peers, &my_id, am_i_host, move |target_peer_id| {
        app_cb
            .borrow()
            .send_ws(&ClientMessage::SetMediaProvider { target_peer_id });
    });
}

fn format_delay_human_ms(ms: f64) -> String {
    let total_s = (ms.max(0.0)) / 1000.0;
    if total_s < 60.0 {
        format!("{:.1} s", total_s)
    } else {
        let m = (total_s / 60.0).floor() as u64;
        let s = total_s - (m as f64) * 60.0;
        format!("{}m {:04.1}s", m, s)
    }
}

fn update_room_mode_ui(app: &SharedApp) {
    let (mode, is_host, live_url) = {
        let st = app.borrow();
        (
            st.room_mode,
            st.role == PeerRole::Host,
            st.streamer_live_url.clone(),
        )
    };
    let is_streamer = mode == RoomMode::Streamer;
    dom::set_text(
        "stab-lab-btn",
        if is_streamer { "Live" } else { "Chamada" },
    );
    dom::set_hidden("streamer-sync-card", !is_streamer);
    dom::set_hidden("voice-pulse-card", is_streamer);
    dom::set_hidden("streamer-host-controls", !(is_streamer && is_host));
    dom::set_hidden("streamer-viewer-controls", !(is_streamer && !is_host));

    let hostname = dom::window()
        .location()
        .hostname()
        .unwrap_or_else(|_| "localhost".into());
    let embed_opt = live_url
        .as_deref()
        .and_then(|u| parse_live_embed_url(u, &hostname));
    if is_streamer && !is_host && embed_opt.is_some() {
        let (lbl, _) = embed_opt.unwrap();
        dom::set_text("btn-toggle-live-embed", &format!("Abrir {} aqui", lbl));
        dom::set_hidden("streamer-live-embed-box", false);
    } else {
        dom::set_hidden("streamer-live-embed-box", true);
    }
}

fn update_media_panel_visibility(app: &SharedApp) {
    let (is_host, is_delegated, show_panel, is_local_req) = {
        let st = app.borrow();
        let loc = st
            .server_info
            .as_ref()
            .map(|i| i.is_local_request)
            .unwrap_or(false);
        (
            st.role == PeerRole::Host,
            st.media_provider_token.is_some(),
            st.can_supply_media(),
            loc,
        )
    };
    dom::set_hidden("host-media-panel", !show_panel);
    dom::set_hidden("media-provider-banner", !is_delegated);
    dom::set_hidden("btn-empty-open-assistant", !show_panel);

    if is_delegated && !is_host {
        // Delegated friend gets YouTube/Drive/URL, Upload 1x, and Local File Sync — hide Host-local Disk & Calib
        dom::set_hidden("ptab-disk", true);
        dom::set_hidden("mtab-disk", true);
        dom::set_hidden("ptab-calib", true);
        dom::set_hidden("mtab-calib", true);
        // Switch active tab to Upload (1x) cleanly
        if let Ok(all) = dom::document().query_selector_all(".ptab") {
            for j in 0..all.length() {
                if let Some(n) = all.item(j) {
                    if let Ok(b) = n.dyn_into::<web_sys::Element>() {
                        let k = b.get_attribute("data-mtab").unwrap_or_default();
                        let active = k == "upload";
                        let _ = b.class_list().toggle_with_force("active", active);
                        dom::set_hidden(&format!("mtab-{}", k), !active);
                    }
                }
            }
        }
    } else if is_host {
        dom::set_hidden("ptab-disk", !is_local_req);
        dom::set_hidden("ptab-calib", false);
    }
}

fn update_live_marker_ui(app: &SharedApp) {
    let (is_streamer, is_host, marker_opt, last_clicked, active_delay, follow_group, nudge_ms) = {
        let st = app.borrow();
        (
            st.room_mode == RoomMode::Streamer,
            st.role == PeerRole::Host,
            st.live_marker.clone(),
            st.last_clicked_marker_id,
            st.active_viewer_live_delay_ms(),
            st.follow_group_delay,
            st.viewer_delay_nudge_ms,
        )
    };
    if !is_streamer {
        return;
    }

    let group_delay_ms = marker_opt
        .as_ref()
        .and_then(|m| m.consensus_delay_ms)
        .unwrap_or(0.0);
    let sample_count = marker_opt.as_ref().map(|m| m.sample_count).unwrap_or(0);

    let badge_ms = if is_host { group_delay_ms } else { active_delay };
    dom::set_text("live-delay-badge", &format_delay_human_ms(badge_ms));

    if is_host {
        let status = match marker_opt {
            Some(ref m) if m.sample_count == 0 => {
                if let Some(prev) = m.consensus_delay_ms {
                    format!(
                        "Sinal #{} ativo! Fale 'JÁ!' na live agora — aguardando viewers (delay anterior: {}).",
                        m.marker_id,
                        format_delay_human_ms(prev)
                    )
                } else {
                    format!(
                        "Sinal #{} ativo! Fale 'JÁ!' ou 'BOTÃO!' na sua live agora e aguarde os viewers clicarem.",
                        m.marker_id
                    )
                }
            }
            Some(_) => format!(
                "Todos os viewers sincronizados em {} de atraso ({} medição/ões).",
                format_delay_human_ms(group_delay_ms),
                sample_count
            ),
            None => "Nenhum sinal disparado ainda. Delay atual do grupo: 0.0 s.".into(),
        };
        dom::set_text("streamer-marker-status", &status);
    } else {
        let waiting_click = marker_opt
            .as_ref()
            .map(|m| m.marker_id > last_clicked)
            .unwrap_or(false);
        if waiting_click {
            dom::set_class("btn-viewer-heard-marker", "live-sync-cta armed");
            dom::set_text(
                "btn-viewer-heard-marker",
                "▶ OUVI \"JÁ!\" / \"BOTÃO!\" NA LIVE AGORA!",
            );
            dom::set_disabled("btn-viewer-heard-marker", false);
        } else if marker_opt.is_some() {
            dom::set_class("btn-viewer-heard-marker", "live-sync-cta synced");
            dom::set_text(
                "btn-viewer-heard-marker",
                "✓ Sincronizado com a Live (aguardando próximo sinal)",
            );
            dom::set_disabled("btn-viewer-heard-marker", true);
        } else {
            dom::set_class("btn-viewer-heard-marker", "live-sync-cta");
            dom::set_text(
                "btn-viewer-heard-marker",
                "Aguardando Streamer disparar o sinal na live...",
            );
            dom::set_disabled("btn-viewer-heard-marker", true);
        }

        let mode_lbl = if follow_group {
            format!(
                "Delay sincronizado do grupo: {} ({} medição/ões)",
                format_delay_human_ms(group_delay_ms),
                sample_count
            )
        } else {
            format!("Usando seu delay individual: {}", format_delay_human_ms(active_delay))
        };
        let nudge_lbl = if nudge_ms.abs() >= 50.0 {
            format!(" · ajuste fino {:+.1}s", nudge_ms / 1000.0)
        } else {
            String::new()
        };
        dom::set_text("viewer-delay-status", &format!("{}{}", mode_lbl, nudge_lbl));
    }
}

fn viewer_click_heard_marker(app: &SharedApp) {
    let client_now = dom::perf_now();
    let result = {
        let mut st = app.borrow_mut();
        if st.room_mode != RoomMode::Streamer || st.role == PeerRole::Host {
            return;
        }
        let Some(ref marker) = st.live_marker else {
            return;
        };
        if marker.marker_id <= st.last_clicked_marker_id {
            return;
        }
        let server_now = st.clock.client_to_server_ms(client_now);
        // Subtract ~220ms human reaction time so live delay reflects true broadcast latency
        let measured = (server_now - marker.triggered_server_ms - 220.0).clamp(0.0, 600_000.0);
        let mid = marker.marker_id;
        st.last_clicked_marker_id = mid;
        st.personal_live_delay_ms = measured;
        st.viewer_delay_nudge_ms = 0.0;
        st.send_ws(&ClientMessage::ReportLiveDelay {
            marker_id: mid,
            delay_ms: measured,
        });
        measured
    };
    update_live_marker_ui(app);
    dom::show_toast(
        &format!(
            "Delay da live medido: {}! Sincronizando com o Streamer e todos os viewers.",
            format_delay_human_ms(result)
        ),
        false,
    );
}

fn update_reaction_ui(app: &SharedApp, test: Option<&ReactionTestState>) {
    let (my_id, is_ctrl) = {
        let st = app.borrow();
        (st.peer_id.clone(), st.can_control())
    };

    if let Some(t) = test {
        dom::set_text(
            "reaction-round-badge",
            &format!("RODADA {}/{}", t.round, t.total_rounds),
        );
        dom::set_class(
            "reaction-round-badge",
            if t.active {
                "badge badge-ok"
            } else {
                "badge badge-muted"
            },
        );
        dom::set_hidden("btn-next-reaction", !(is_ctrl && t.active && t.round < t.total_rounds));
        dom::set_hidden("btn-stop-reaction", !(is_ctrl && t.active));
    } else {
        dom::set_text("reaction-round-badge", "PRONTO");
        dom::set_class("reaction-round-badge", "badge badge-muted");
        dom::set_hidden("btn-next-reaction", true);
        dom::set_hidden("btn-stop-reaction", true);
    }

    let app_cb = app.clone();
    ui::render_reaction_analysis(test, &my_id, move |delta_ms| {
        let new_val = {
            let mut st = app_cb.borrow_mut();
            let v = (st.controller.personal_offset_ms + delta_ms).clamp(-500.0, 500.0);
            st.controller.personal_offset_ms = (v / 5.0).round() * 5.0;
            st.controller.personal_offset_ms
        };
        apply_personal_offset_ui(new_val);
        dom::show_toast(
            &format!("Compensação ajustada para {:+.0} ms!", new_val),
            false,
        );
    });
}

fn apply_personal_offset_ui(offset_ms: f64) {
    dom::set_input_val("offset-slider", &(offset_ms as i32).to_string());
    dom::set_text("personal-offset-badge", &format!("{:+.0} ms", offset_ms));
    dom::set_text("btn-tv-offset", &format!("Áudio TV: {:+.0}ms", offset_ms));
    dom::storage_set("cinesync_personal_offset", &format!("{:.0}", offset_ms));
}

fn should_use_hls(m: &MediaDescriptor, use_compat: bool) -> bool {
    if m.hls_url.is_none() || !hls_bridge::can_use_hls() {
        return false;
    }
    if use_compat || m.mode == MediaSourceMode::HostFfmpegCompat {
        return true;
    }
    // Multi-audio files ALWAYS use HLS so every browser plays the exact Host-selected language track!
    if m.audio_tracks.len() >= 2 || m.active_audio_track > 0 {
        return true;
    }
    if m.inspection.needs_audio_transcode {
        return true;
    }
    let c = m.inspection.container.to_ascii_lowercase();
    let fname_lower = m.file_name.to_ascii_lowercase();
    let is_firefox_needs_hls = c.contains("matroska")
        || c.contains("mkv")
        || c.contains("avi")
        || c.contains("quicktime")
        || c.contains("mov")
        || fname_lower.ends_with(".mkv")
        || fname_lower.ends_with(".mpk")
        || fname_lower.ends_with(".avi")
        || fname_lower.ends_with(".mov");
    if is_firefox_needs_hls
        && (hls_bridge::is_firefox() || hls_bridge::is_ios() || hls_bridge::is_smart_tv())
    {
        return true;
    }
    if (hls_bridge::is_ios() || hls_bridge::is_smart_tv()) && !c.contains("mp4") {
        return true;
    }
    if m.ffmpeg_available && !m.video_remux_safe && !m.inspection.video_codecs.is_empty() {
        let needs_video_transcode = m.inspection.video_codecs.iter().any(|v| {
            let vl = v.to_ascii_lowercase();
            vl.contains("hevc") || vl.contains("h.265") || vl.contains("mpeg-4")
        });
        if needs_video_transcode {
            return true;
        }
    }
    false
}

fn render_audio_track_controls(media: Option<&MediaDescriptor>, is_host: bool) {
    let Some(m) = media else {
        dom::set_hidden("audio-track-select", true);
        dom::set_hidden("audio-track-badge", true);
        return;
    };
    if m.audio_tracks.len() < 2 {
        dom::set_hidden("audio-track-select", true);
        dom::set_hidden("audio-track-badge", true);
        return;
    }

    if is_host && m.ffmpeg_available {
        let opts: String = m
            .audio_tracks
            .iter()
            .map(|t| {
                format!(
                    r#"<option value="{}">Áudio: {}</option>"#,
                    t.index,
                    dom::escape_html(&t.label)
                )
            })
            .collect();
        if let Some(sel) = dom::select_el("audio-track-select") {
            sel.set_inner_html(&opts);
            sel.set_value(&m.active_audio_track.to_string());
        }
        dom::set_hidden("audio-track-select", false);
        dom::set_hidden("audio-track-badge", true);
    } else {
        let active_lbl = m
            .audio_tracks
            .get(m.active_audio_track)
            .map(|t| t.label.as_str())
            .unwrap_or("Padrão");
        dom::set_text("audio-track-badge", &format!("Áudio: {}", active_lbl));
        dom::set_hidden("audio-track-select", true);
        dom::set_hidden("audio-track-badge", false);
    }
}

fn update_subtitle_offset_ui(app: &SharedApp, offset_ms: f64, is_host: bool) {
    let has_subs = app
        .borrow()
        .media
        .as_ref()
        .map(|m| !m.subtitles.is_empty())
        .unwrap_or(false);
    let label = if offset_ms.abs() < 0.5 {
        "0 ms".to_string()
    } else {
        format!("{:+.0} ms", offset_ms)
    };
    dom::set_text("sub-offset-val", &label);
    let show_bar = has_subs && (is_host || offset_ms.abs() >= 1.0);
    dom::set_hidden("subtitle-sync-bar", !show_bar);
    dom::set_hidden("sub-sync-host-controls", !is_host);
}

fn apply_selected_subtitle_track(chosen: i32) {
    if let Some(v) = dom::video_el() {
        if let Some(tracks) = v.text_tracks() {
            for i in 0..tracks.length() {
                if let Some(track) = tracks.get(i) {
                    let mode = if i as i32 == chosen {
                        web_sys::TextTrackMode::Showing
                    } else {
                        web_sys::TextTrackMode::Disabled
                    };
                    track.set_mode(mode);
                }
            }
        }
    }
}

fn apply_subtitle_offset_to_video(app: &SharedApp, offset_ms: f64) {
    let Some(v) = dom::video_el() else { return };
    // Fast 0ms path: shift loaded VTTCues directly in browser memory
    if hls_bridge::subs_apply_offset(&v, offset_ms) {
        return;
    }
    // Fallback for read-only cues (older Smart TV / Safari) or unloaded tracks: reload track src with ?offset_ms=
    let (subs, chosen) = {
        let st = app.borrow();
        let list = st
            .media
            .as_ref()
            .map(|m| m.subtitles.clone())
            .unwrap_or_default();
        (list, st.selected_subtitle_idx)
    };
    if subs.is_empty() {
        return;
    }
    let children = v.children();
    for i in 0..children.length() {
        if let Some(el) = children.item(i) {
            if el.tag_name().eq_ignore_ascii_case("track") {
                if let Some(sub) = subs.get(i as usize) {
                    if let Ok(tr) = el.dyn_into::<HtmlTrackElement>() {
                        tr.set_src(&format!("{}?offset_ms={:.0}", sub.url, offset_ms));
                    }
                }
            }
        }
    }
    apply_selected_subtitle_track(chosen);
}

fn attach_subtitles_and_sync_ui(
    app: &SharedApp,
    v: &web_sys::HtmlVideoElement,
    m: &MediaDescriptor,
    is_host: bool,
) {
    while let Some(child) = v.first_child() {
        let _ = v.remove_child(&child);
    }

    let (sub_offset, prev_choice) = {
        let st = app.borrow();
        (st.subtitle_offset_ms, st.selected_subtitle_idx)
    };

    // Determine individual user subtitle choice (persisted in localStorage, 100% independent per person!)
    let chosen: i32 = if m.subtitles.is_empty() {
        -1
    } else if prev_choice >= -1 && (prev_choice as usize) < m.subtitles.len() {
        prev_choice
    } else {
        match dom::storage_get("cinesync_sub_pref").as_deref() {
            Some("off") => -1,
            Some(saved) => saved
                .parse::<i32>()
                .ok()
                .filter(|&idx| idx >= 0 && (idx as usize) < m.subtitles.len())
                .unwrap_or(0),
            None => 0,
        }
    };
    app.borrow_mut().selected_subtitle_idx = chosen;

    let mut sub_opts = String::from(r#"<option value="-1">Legenda: Off</option>"#);
    for (idx, sub) in m.subtitles.iter().enumerate() {
        if let Ok(tr_el) = dom::document().create_element("track") {
            if let Ok(track) = tr_el.dyn_into::<HtmlTrackElement>() {
                track.set_kind("subtitles");
                track.set_label(&sub.label);
                if let Some(ref lang) = sub.language {
                    track.set_srclang(lang);
                }
                let url = if sub_offset.abs() >= 1.0 {
                    format!("{}?offset_ms={:.0}", sub.url, sub_offset)
                } else {
                    sub.url.clone()
                };
                track.set_src(&url);
                if idx as i32 == chosen {
                    track.set_default(true);
                }
                hls_bridge::subs_watch_track(track.as_ref(), v, 0.0);
                let _ = v.append_child(&track);
            }
        }
        sub_opts.push_str(&format!(
            r#"<option value="{}">{}</option>"#,
            idx,
            dom::escape_html(&sub.label)
        ));
    }

    if let Some(sel) = dom::select_el("subtitle-select") {
        sel.set_inner_html(&sub_opts);
        dom::set_hidden("subtitle-select", m.subtitles.is_empty());
        sel.set_value(&chosen.to_string());
    }
    apply_selected_subtitle_track(chosen);
    update_subtitle_offset_ui(app, sub_offset, is_host);
}

fn apply_media_to_stage(app: &SharedApp, media: Option<&MediaDescriptor>) {
    let (use_compat, local_url, is_host, can_supply, tv_mode, start_sec) = {
        let mut st = app.borrow_mut();
        st.video_error_visible = false;
        st.autoplay_blocked = false;
        st.audio_only_warned_src.clear();
        st.pending_blob_restore = None;
        (
            st.use_compat_stream,
            st.local_object_url.clone(),
            st.role == PeerRole::Host,
            st.can_supply_media(),
            st.tv_mode,
            (st.timeline.anchor_media_ms / 1000.0).max(0.0),
        )
    };

    hls_bridge::hls_destroy();
    dom::set_hidden("stage-error-overlay", true);
    dom::set_hidden("stage-autoplay-overlay", true);
    dom::set_hidden("stage-local-needed-overlay", true);
    render_audio_track_controls(media, is_host);

    let Some(m) = media else {
        ui::render_media_info(None, use_compat);
        dom::set_hidden("subtitle-sync-bar", true);
        dom::set_hidden("btn-download-movie-once", true);
        dom::set_hidden("btn-open-file-assistant", !can_supply);
        dom::set_hidden("stage-empty", false);
        dom::set_hidden("calibration-canvas", true);
        dom::set_hidden("youtube-player-wrap", true);
        dom::set_hidden("guest-local-picker", true);
        yt::unload();
        prefetch::reset();
        if let Some(v) = dom::video_el() {
            let _ = v.pause();
            let _ = v.remove_attribute("src");
            v.load();
        }
        update_assistant_launcher_button(app);
        return;
    };

    let use_hls = matches!(
        m.mode,
        MediaSourceMode::HostStream | MediaSourceMode::HostFfmpegCompat
    ) && should_use_hls(m, use_compat);
    ui::render_media_info(Some(m), use_compat || use_hls);
    dom::set_hidden("stage-empty", true);

    // Always expose 1-click "Baixar (1x)" download link when a downloadable stream is active
    let downloadable = matches!(
        m.mode,
        MediaSourceMode::HostStream
            | MediaSourceMode::HostFfmpegCompat
            | MediaSourceMode::RemoteProxy
    ) && m.stream_url.is_some();
    if let Some(dl_btn) = dom::el("btn-download-movie-once") {
        if downloadable {
            let base = m.stream_url.as_deref().unwrap_or("");
            let sep = if base.contains('?') { "&" } else { "?" };
            let _ = dl_btn.set_attribute("href", &format!("{}{}download=1", base, sep));
            let _ = dl_btn.set_attribute("download", &m.file_name);
            dom::set_hidden("btn-download-movie-once", false);
        } else {
            dom::set_hidden("btn-download-movie-once", true);
        }
    }

    let show_assistant_btn = matches!(
        m.mode,
        MediaSourceMode::LocalFileSync
            | MediaSourceMode::HostStream
            | MediaSourceMode::HostFfmpegCompat
            | MediaSourceMode::RemoteProxy
    );
    dom::set_hidden("btn-open-file-assistant", !show_assistant_btn);

    match m.mode {
        MediaSourceMode::CalibrationPattern => {
            dom::set_hidden("subtitle-sync-bar", true);
            dom::set_hidden("calibration-canvas", false);
            dom::set_hidden("youtube-player-wrap", true);
            dom::set_hidden("cinema-video", true);
            dom::set_hidden("guest-local-picker", true);
            yt::unload();
            prefetch::reset();
            if let Some(v) = dom::video_el() {
                let _ = v.pause();
            }
        }
        MediaSourceMode::YouTube => {
            dom::set_hidden("subtitle-sync-bar", true);
            dom::set_hidden("calibration-canvas", true);
            dom::set_hidden("cinema-video", true);
            dom::set_hidden("youtube-player-wrap", false);
            dom::set_hidden("guest-local-picker", true);
            prefetch::reset();
            if let Some(v) = dom::video_el() {
                let _ = v.pause();
                let _ = v.remove_attribute("src");
                v.load();
            }
            if let Some(ref vid_id) = m.external_id {
                yt::load(vid_id, start_sec);
                let vol = dom::input_el("volume-slider")
                    .map(|i| i.value_as_number() * 100.0)
                    .unwrap_or(90.0);
                yt::set_volume(vol);
            }
        }
        MediaSourceMode::LocalFileSync => {
            dom::set_hidden("subtitle-sync-bar", true);
            dom::set_hidden("calibration-canvas", true);
            dom::set_hidden("youtube-player-wrap", true);
            dom::set_hidden("cinema-video", false);
            dom::set_hidden("guest-local-picker", is_host && local_url.is_some());
            yt::unload();
            prefetch::reset();
            dom::set_text(
                "guest-local-desc",
                &format!(
                    "Arquivo esperado: {} ({}) — selecione sua cópia local para sincronizar com 0 banda.",
                    m.file_name,
                    dom::format_bytes(m.file_size)
                ),
            );
            dom::set_text(
                "stage-local-needed-desc",
                &format!(
                    "Procure o arquivo \"{}\" ({}) na sua pasta Downloads.",
                    m.file_name,
                    dom::format_bytes(m.file_size)
                ),
            );
            if let (Some(v), Some(url)) = (dom::video_el(), local_url) {
                dom::set_hidden("stage-local-needed-overlay", true);
                v.set_src(&url);
                v.load();
            } else {
                // Non-tech-friendly: auto-open the Guided Visual Overlay so the user never stares at a black screen!
                dom::set_hidden("stage-local-needed-overlay", false);
                if !tv_mode {
                    open_file_assistant(app);
                }
            }
        }
        MediaSourceMode::HostStream
        | MediaSourceMode::HostFfmpegCompat
        | MediaSourceMode::RemoteProxy => {
            dom::set_hidden("calibration-canvas", true);
            dom::set_hidden("youtube-player-wrap", true);
            dom::set_hidden("cinema-video", false);
            dom::set_hidden("guest-local-picker", true);
            yt::unload();

            if let Some(v) = dom::video_el() {
                attach_subtitles_and_sync_ui(app, &v, m, is_host);

                if use_hls {
                    if let Some(ref hls_url) = m.hls_url {
                        prefetch::reset();
                        if hls_bridge::hls_load(&v, hls_url, start_sec) {
                            update_assistant_launcher_button(app);
                            return;
                        }
                    }
                }

                let src = if use_compat {
                    m.compat_stream_url
                        .as_deref()
                        .or(m.stream_url.as_deref())
                        .unwrap_or("")
                } else {
                    m.stream_url.as_deref().unwrap_or("")
                };

                if !src.is_empty() {
                    if start_sec > 0.05 {
                        app.borrow_mut().pending_blob_restore = Some((start_sec, 1.0, false));
                    }
                    v.set_src(src);
                    v.load();
                    if !use_compat && !hls_bridge::is_low_memory() && m.file_size > 0 {
                        prefetch::start(src, m.file_size as f64, &m.inspection.mime_type);
                    } else {
                        prefetch::reset();
                    }
                }
            }
        }
    }
    update_assistant_launcher_button(app);
    if app.borrow().file_assistant_open {
        sync_file_assistant_layout(app);
    }
}

fn load_tv_active_rooms(app: SharedApp) {
    spawn_local(async move {
        let Some(container) = dom::el("tv-active-rooms") else {
            return;
        };
        match dom::fetch_json::<Vec<RoomInfoResp>>("/api/rooms").await {
            Ok(rooms) if !rooms.is_empty() => {
                container.set_inner_html("");
                for room in rooms {
                    let Ok(btn) = dom::document().create_element("button") else {
                        continue;
                    };
                    btn.set_class_name("tv-room-btn");
                    let media_part = room
                        .media_title
                        .as_deref()
                        .map(|t| format!(" · {}", dom::escape_html(t)))
                        .unwrap_or_default();
                    let pw_part = if room.has_password { " (com senha)" } else { "" };
                    btn.set_inner_html(&format!(
                        r#"<span>▶ {}{}{}</span><code>{} · {} online</code>"#,
                        dom::escape_html(&room.room_name),
                        pw_part,
                        media_part,
                        dom::escape_html(&room.room_id),
                        room.peer_count
                    ));
                    let app_c = app.clone();
                    let rid = room.room_id.clone();
                    let cb = Closure::wrap(Box::new(move || {
                        enter_tv_room(app_c.clone(), rid.clone());
                    }) as Box<dyn FnMut()>);
                    let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
                    cb.forget();
                    let _ = container.append_child(&btn);
                }
            }
            Ok(_) => {
                container.set_inner_html(
                    r#"<div class="muted" style="text-align:center">Nenhuma sala aberta ainda neste servidor. Crie uma sala no PC do Host e recarregue, ou digite o código abaixo.</div>"#,
                );
            }
            Err(_) => {
                container.set_inner_html(
                    r#"<div class="muted" style="text-align:center">Digite o código de 4 dígitos da sala abaixo.</div>"#,
                );
            }
        }
    });
}

fn enter_tv_room(app: SharedApp, raw_code: String) {
    let clean = raw_code.trim().to_ascii_uppercase();
    if clean.is_empty() {
        dom::show_toast("Digite o código da sala.", true);
        return;
    }
    let code = if clean.starts_with("CINE-") || clean.contains('-') {
        clean
    } else {
        format!("CINE-{}", clean)
    };
    let pw = {
        let p = dom::input_val("tv-room-password").trim().to_string();
        if p.is_empty() { None } else { Some(p) }
    };
    {
        let mut st = app.borrow_mut();
        st.tv_mode = true;
        st.player_only = true;
        st.last_mouse_move_client_ms = dom::perf_now();
    }
    if let Some(body) = dom::document().body() {
        let _ = body.class_list().add_1("player-only-mode");
        let _ = body.class_list().add_1("tv-mode");
    }
    dom::set_hidden("tv-join-view", true);
    dom::set_hidden("lobby-view", true);
    dom::set_hidden("room-view", false);
    if let Ok(hist) = dom::window().history() {
        let _ = hist.replace_state_with_url(
            &JsValue::NULL,
            "",
            Some(&format!("/?room={}&view=tv&nick=Smart%20TV", code)),
        );
    }
    connect_room(app, code, "Smart TV".into(), None, pw);
}

fn submit_reaction_now(app: &SharedApp, source: &str) {
    let client_now = dom::perf_now();
    let payload = {
        let mut st = app.borrow_mut();
        let (test_id, round, stimulus_server_ms, active) = match st.reaction_test {
            Some(ref test) => (test.test_id, test.round, test.stimulus_server_ms, test.active),
            None => return,
        };
        if !active {
            return;
        }
        let key = (test_id, round);
        if st.reaction_submitted_round == Some(key) {
            return;
        }
        let server_now = st.clock.client_to_server_ms(client_now);
        let fire_time = stimulus_server_ms - st.controller.personal_offset_ms;
        if server_now < fire_time - 20.0 {
            dom::show_toast("Cedo demais. Espere o sinal branco + BIP.", true);
            return;
        }
        st.reaction_submitted_round = Some(key);
        let unc = st.clock.estimate().uncertainty_ms;
        let personal_off = st.controller.personal_offset_ms;
        // Report effective server time adjusted for personal offset so reaction aligns to perceptual event
        let adjusted_press = server_now + personal_off;
        let reaction_ms = adjusted_press - stimulus_server_ms;
        let msg = ClientMessage::SubmitReaction {
            test_id,
            round,
            pressed_server_ms: adjusted_press,
            personal_offset_ms: personal_off,
            clock_uncertainty_ms: unc,
            source: source.into(),
        };
        st.send_ws(&msg);
        Some(reaction_ms)
    };

    if let Some(rt) = payload {
        dom::set_class("reaction-pad", "reaction-pad done");
        dom::set_text(
            "reaction-pad",
            &format!("Registrado: {:.0} ms! Aguardando demais / próxima rodada...", rt),
        );
        dom::set_disabled("reaction-pad", true);
    }
}

fn start_raf_loop(app: SharedApp) {
    let f: Rc<RefCell<Option<Closure<dyn FnMut()>>>> = Rc::new(RefCell::new(None));
    let g = f.clone();
    let app_raf = app.clone();

    *g.borrow_mut() = Some(Closure::wrap(Box::new(move || {
        tick_frame(&app_raf);
        let _ = dom::window()
            .request_animation_frame(f.borrow().as_ref().unwrap().as_ref().unchecked_ref());
    }) as Box<dyn FnMut()>));

    let _ = dom::window()
        .request_animation_frame(g.borrow().as_ref().unwrap().as_ref().unchecked_ref());

    // Background-tab watchdog: when the user focuses Discord / another window, Chrome stops
    // requestAnimationFrame. This 200ms timer keeps Pause/Play, pre-buffer, and NTP pings alive!
    let app_bg = app;
    let bg_cb = Closure::wrap(Box::new(move || {
        let now = dom::perf_now();
        let stale = now - app_bg.borrow().last_tick_client_ms >= 180.0;
        if stale {
            tick_frame(&app_bg);
        }
    }) as Box<dyn FnMut()>);
    let _ = dom::window().set_interval_with_callback_and_timeout_and_arguments_0(
        bg_cb.as_ref().unchecked_ref(),
        200,
    );
    bg_cb.forget();
}

fn tick_frame(app: &SharedApp) {
    let client_now = dom::perf_now();

    let (
        in_room,
        server_now,
        eff_server_now,
        live_wait_ms,
        clock_est,
        clock_locked,
        is_calib,
        is_yt,
        is_streaming,
        min_buffer_secs,
        timeline,
        pulse_opt,
        react_opt,
        personal_off,
        peer_count,
    ) = {
        let mut st = app.borrow_mut();
        st.last_tick_client_ms = client_now;
        let in_room = !st.room_id.is_empty() && st.ws.is_some();
        if !in_room {
            return;
        }

        // 1. Periodic NTP Clock Ping (fast 12-sample burst at 120ms, then every 2000ms)
        let ping_interval = if st.clock.estimate().sample_count < 12 {
            120.0
        } else {
            2000.0
        };
        if client_now - st.last_ping_client_ms >= ping_interval {
            st.last_ping_client_ms = client_now;
            st.ping_seq += 1;
            let seq = st.ping_seq;
            st.send_ws(&ClientMessage::ClockPing {
                seq,
                t0_client_ms: client_now,
            });
        }

        let est = st.clock.estimate();
        let server_now = st.clock.client_to_server_ms(client_now);
        let viewer_delay_ms = st.active_viewer_live_delay_ms();
        let (eff_timeline, eff_server_now, live_wait_ms) = if viewer_delay_ms > 50.0 {
            let (dtl, wait_opt) =
                evaluate_delayed_timeline(&st.timeline_history, &st.timeline, server_now, viewer_delay_ms);
            (dtl, server_now - viewer_delay_ms, wait_opt)
        } else {
            (st.timeline.clone(), server_now, None)
        };
        (
            in_room,
            server_now,
            eff_server_now,
            live_wait_ms,
            est,
            st.clock.is_locked(),
            st.is_calibration_mode(),
            st.is_youtube_mode(),
            st.is_streaming_mode(),
            st.settings.min_buffer_secs,
            eff_timeline,
            st.pulse.clone(),
            st.reaction_test.clone(),
            st.controller.personal_offset_ms,
            st.peers.len(),
        )
    };

    if !in_room {
        return;
    }

    // 2. Drive Media Synchronization (WASM Calibration Canvas OR HTML5 <video>)
    let mut banner_text: Option<String> = live_wait_ms
        .filter(|w| *w > 400.0)
        .map(|w| format!("Aguardando cena chegar na live em {}...", dom::format_buffer_duration_ms(w)));

    if is_calib {
        let (calib_pos, calib_playing, play_beep) = {
            let mut st = app.borrow_mut();
            let dt = if st.calib_last_client_ms > 0.0 {
                (client_now - st.calib_last_client_ms).clamp(0.0, 200.0)
            } else {
                16.6
            };
            st.calib_last_client_ms = client_now;

            if st.calib_playing {
                st.calib_media_ms += dt * st.calib_rate;
            }

            let actual = st.calib_media_ms;
            let paused = !st.calib_playing;
            let action = st.controller.evaluate(
                &timeline,
                eff_server_now,
                client_now,
                actual,
                paused,
                4,
                clock_locked,
            );

            match action {
                SyncAction::None => {}
                SyncAction::PauseAt {
                    target_media_ms,
                    should_seek,
                } => {
                    st.calib_playing = false;
                    if should_seek {
                        st.calib_media_ms = target_media_ms;
                    }
                    if timeline.waiting_barrier {
                        banner_text = Some("Sincronizando buffer entre participantes...".into());
                    }
                }
                SyncAction::WaitForScheduledStart {
                    target_media_ms,
                    wait_ms,
                    should_seek,
                } => {
                    st.calib_playing = false;
                    if should_seek {
                        st.calib_media_ms = target_media_ms;
                    }
                    banner_text = Some(format!("Iniciando sincronizados em {:.0} ms...", wait_ms));
                }
                SyncAction::PlayWithRate { playback_rate, .. } => {
                    st.calib_playing = true;
                    st.calib_rate = playback_rate;
                }
                SyncAction::HardSeek {
                    seek_to_media_ms,
                    resume_playing,
                    ..
                } => {
                    st.calib_media_ms = seek_to_media_ms;
                    st.calib_playing = resume_playing;
                }
            }

            // Trigger 1kHz tick on every whole second boundary during calibration playback!
            let sec_idx = (st.calib_media_ms / 1000.0).floor() as i64;
            let mut beep = false;
            if st.calib_playing && sec_idx != st.calib_last_beep_sec {
                st.calib_last_beep_sec = sec_idx;
                beep = true;
            }
            (st.calib_media_ms, st.calib_playing, beep)
        };

        if play_beep {
            let vol = dom::input_el("volume-slider")
                .map(|i| i.value_as_number() as f32)
                .unwrap_or(0.5);
            if vol > 0.01 {
                app.borrow_mut()
                    .audio_lab
                    .schedule_beep(1000.0, 55.0, (vol * 0.25).clamp(0.01, 0.35), 0.0);
            }
        }

        if let Some(canvas) = dom::canvas_el("calibration-canvas") {
            telemetry::draw_calibration_pattern(
                &canvas,
                calib_pos,
                calib_playing,
                personal_off,
                clock_est.uncertainty_ms,
                peer_count,
            );
        }
    } else if is_yt {
        // Official YouTube IFrame Player NTP Sync Controller
        if yt::is_ready() {
            let actual_ms = yt::current_time_ms();
            let yt_state = yt::player_state(); // -1 unstarted, 0 ended, 1 playing, 2 paused, 3 buffering, 5 cued
            let target_ms = app
                .borrow()
                .controller
                .target_media_ms(&timeline, eff_server_now);

            if timeline.waiting_barrier {
                banner_text = Some("Sincronizando YouTube entre participantes...".into());
                if yt_state == 1 {
                    yt::pause();
                }
                let need_send = app.borrow().last_ready_sent_seq < timeline.seq;
                if need_send {
                    if (actual_ms - timeline.anchor_media_ms).abs() > 250.0 {
                        yt::seek_to(timeline.anchor_media_ms / 1000.0);
                    }
                    let waited = client_now - app.borrow().barrier_entered_client_ms;
                    if yt_state != 3 || waited > 1500.0 {
                        let buf = yt::buffered_ahead_ms();
                        let mut st = app.borrow_mut();
                        st.last_ready_sent_seq = timeline.seq;
                        st.send_ws(&ClientMessage::PeerReady {
                            seq: timeline.seq,
                            buffered_ahead_ms: buf,
                        });
                    }
                }
                app.borrow_mut().controller.record_external_sync(
                    actual_ms - target_ms,
                    timeline.playback_rate,
                    SyncStatus::Buffering,
                );
            } else if !timeline.is_playing {
                if yt_state == 1 {
                    yt::pause();
                }
                let drift = actual_ms - target_ms;
                let last_seek = app.borrow().yt_last_seek_client_ms;
                if drift.abs() > 200.0 && (client_now - last_seek) >= 800.0 {
                    app.borrow_mut().yt_last_seek_client_ms = client_now;
                    yt::seek_to(target_ms / 1000.0);
                }
                app.borrow_mut().controller.record_external_sync(
                    drift,
                    timeline.playback_rate,
                    if clock_locked {
                        SyncStatus::Locked
                    } else {
                        SyncStatus::Calibrating
                    },
                );
            } else if !clock_locked {
                app.borrow_mut().controller.record_external_sync(
                    0.0,
                    timeline.playback_rate,
                    SyncStatus::Calibrating,
                );
            } else {
                let effective_start = timeline.anchor_server_ms - personal_off;
                let wait_ms = effective_start - eff_server_now;
                if wait_ms > 15.0 {
                    if yt_state == 1 {
                        yt::pause();
                    }
                    banner_text = Some(format!("Iniciando YouTube juntos em {:.0} ms...", wait_ms));
                    app.borrow_mut().controller.record_external_sync(
                        actual_ms - timeline.anchor_media_ms,
                        timeline.playback_rate,
                        SyncStatus::Buffering,
                    );
                } else {
                    yt::set_rate(timeline.playback_rate);
                    if yt_state != 1 && yt_state != 3 {
                        yt::play();
                    }
                    let drift = actual_ms - target_ms;
                    let last_seek = app.borrow().yt_last_seek_client_ms;
                    let status = if yt_state == 3 {
                        SyncStatus::Buffering
                    } else if drift.abs() > 240.0 && (client_now - last_seek) >= 2600.0 {
                        app.borrow_mut().yt_last_seek_client_ms = client_now;
                        // Predictive lead (~180ms) so after YT keyframe seek it lands on target
                        yt::seek_to((target_ms + 180.0 * timeline.playback_rate) / 1000.0);
                        SyncStatus::Seeking
                    } else if drift.abs() <= 240.0 {
                        SyncStatus::Locked
                    } else {
                        SyncStatus::MicroWarp
                    };
                    app.borrow_mut().controller.record_external_sync(
                        drift,
                        timeline.playback_rate,
                        status,
                    );
                }
            }
        } else {
            banner_text = Some("Carregando player oficial do YouTube...".into());
        }
    } else if let Some(video) = dom::video_el() {
        let has_src = hls_bridge::hls_is_active()
            || !video.get_attribute("src").unwrap_or_default().is_empty();
        if has_src {
            let actual_ms = {
                let t = video.current_time();
                if t.is_finite() { t * 1000.0 } else { 0.0 }
            };
            let paused = video.paused();
            let ready_state = video.ready_state();
            let seeking = video.seeking();
            let video_err_visible = app.borrow().video_error_visible;

            if !timeline.waiting_barrier && ready_state < 2 && !video_err_visible {
                banner_text = Some("Carregando vídeo...".into());
            }

            // Pre-buffer barrier check (uses native playable `<video>.buffered` so playback never starts early!)
            if timeline.waiting_barrier {
                let buf_ms = app.borrow().native_buffered_ahead_ms();
                let dur_ms = app.borrow().current_duration_ms();
                let required_ms = if is_streaming && min_buffer_secs > 0.1 {
                    let raw = min_buffer_secs * 1000.0;
                    if dur_ms > 0.0 {
                        let remaining = (dur_ms - timeline.anchor_media_ms).max(0.0);
                        raw.min((remaining - 1000.0).max(0.0))
                    } else {
                        raw
                    }
                } else {
                    0.0
                };

                banner_text = if required_ms > 500.0 {
                    Some(format!(
                        "Pré-carregando buffer: {:.1}s / {:.0}s...",
                        buf_ms / 1000.0,
                        required_ms / 1000.0
                    ))
                } else {
                    Some("Sincronizando buffer entre todos os participantes...".into())
                };

                let need_send = app.borrow().last_ready_sent_seq < timeline.seq;
                if need_send {
                    let target_sec = (timeline.anchor_media_ms / 1000.0).max(0.0);
                    if ready_state >= 1 && (video.current_time() - target_sec).abs() > 0.08 {
                        video.set_current_time(target_sec);
                    }

                    // Track whether browser is still actively growing its buffer
                    let (waited, stalled_growth_ms) = {
                        let mut st = app.borrow_mut();
                        if buf_ms > st.barrier_best_buffered_ms + 250.0 {
                            st.barrier_best_buffered_ms = buf_ms;
                            st.barrier_last_growth_client_ms = client_now;
                        }
                        (
                            client_now - st.barrier_entered_client_ms,
                            client_now - st.barrier_last_growth_client_ms,
                        )
                    };

                    let ready = if required_ms > 500.0 {
                        // Ready when: (1) full 15s buffered, OR (2) browser paused-preload ceiling reached
                        // (>=1.5s buffered and unchanged for 2.5s), OR (3) slow-link 12s fallback with playable data.
                        (ready_state >= 3 && buf_ms >= required_ms)
                            || (ready_state >= 3 && buf_ms >= 1_500.0 && stalled_growth_ms >= 2_500.0)
                            || (ready_state >= 2 && waited >= 12_000.0)
                    } else {
                        ready_state >= 3 || (ready_state >= 2 && waited > 400.0)
                    };

                    if ready {
                        let mut st = app.borrow_mut();
                        st.last_ready_sent_seq = timeline.seq;
                        st.send_ws(&ClientMessage::PeerReady {
                            seq: timeline.seq,
                            buffered_ahead_ms: buf_ms,
                        });
                    }
                }
            }

            let action = app.borrow_mut().controller.evaluate_with_seeking(
                &timeline,
                eff_server_now,
                client_now,
                actual_ms,
                paused,
                ready_state,
                seeking,
                clock_locked,
            );

            match action {
                SyncAction::None => {}
                SyncAction::PauseAt {
                    target_media_ms,
                    should_seek,
                } => {
                    dom::set_hidden("stage-autoplay-overlay", true);
                    if !video.paused() {
                        let _ = video.pause();
                    }
                    if should_seek && ready_state >= 1 {
                        video.set_current_time((target_media_ms / 1000.0).max(0.0));
                    }
                }
                SyncAction::WaitForScheduledStart {
                    target_media_ms,
                    wait_ms,
                    should_seek,
                } => {
                    dom::set_hidden("stage-autoplay-overlay", true);
                    if !video.paused() {
                        let _ = video.pause();
                    }
                    if should_seek && ready_state >= 1 {
                        video.set_current_time((target_media_ms / 1000.0).max(0.0));
                    }
                    banner_text = Some(format!("Iniciando juntos em {:.0} ms...", wait_ms));
                }
                SyncAction::PlayWithRate { playback_rate, .. } => {
                    hls_bridge::set_preserves_pitch(&video, true);
                    let rate_diff = (video.playback_rate() - playback_rate).abs();
                    let returning_base = (playback_rate - timeline.playback_rate).abs() < 0.001;
                    let last_set = app.borrow().last_rate_set_client_ms;
                    // Smooth rate-limiting (>= 120ms between micro-adjustments) prevents 60Hz audio
                    // resampler resets in Firefox/Chrome while snapping immediately back to base rate!
                    if rate_diff > 0.002
                        && (returning_base || rate_diff >= 0.025 || (client_now - last_set) >= 120.0)
                    {
                        app.borrow_mut().last_rate_set_client_ms = client_now;
                        video.set_playback_rate(playback_rate);
                    }
                    if video.paused() && ready_state >= 2 {
                        attempt_video_play(app, &video, client_now);
                    }
                }
                SyncAction::HardSeek {
                    seek_to_media_ms,
                    resume_playing,
                    ..
                } => {
                    if ready_state >= 1 {
                        let dur = video.duration();
                        let mut target_sec = (seek_to_media_ms / 1000.0).max(0.0);
                        if dur.is_finite() && dur > 0.2 {
                            target_sec = target_sec.min((dur - 0.05).max(0.0));
                        }
                        {
                            let mut st = app.borrow_mut();
                            st.seek_requested_at_ms = Some(client_now);
                            st.last_rate_set_client_ms = client_now;
                        }
                        if hls_bridge::hls_is_active() && (ready_state < 2 || seeking) {
                            hls_bridge::hls_nudge_stall(target_sec);
                        }
                        video.set_current_time(target_sec);
                        video.set_playback_rate(timeline.playback_rate);
                        if resume_playing && video.paused() {
                            attempt_video_play(app, &video, client_now);
                        }
                    }
                }
            }
        }
    }

    // Update stage barrier/countdown banner
    if let Some(txt) = banner_text {
        dom::set_text("stage-banner", &txt);
        dom::set_hidden("stage-banner", false);
    } else {
        dom::set_hidden("stage-banner", true);
    }

    // 3. Synchronized Audiovisual Pulse (Voice-Call Metronome)
    if let Some(ref pulse) = pulse_opt {
        if pulse.active && clock_locked {
            // Apply personal Bluetooth/audio offset so the user's beep fires early enough
            // to hit their ears simultaneously with everyone else!
            let effective_now = server_now + personal_off;
            let rel = effective_now - pulse.epoch_server_ms;
            if rel >= 0.0 {
                let beat = (rel / pulse.interval_ms).floor() as u32;
                if beat < pulse.total_beats {
                    let should_fire = {
                        let mut st = app.borrow_mut();
                        if st.last_pulse_beat_played != Some(beat) {
                            st.last_pulse_beat_played = Some(beat);
                            st.flash_until_client_ms = client_now + 130.0;
                            true
                        } else {
                            false
                        }
                    };
                    if should_fire {
                        let play_audio = dom::input_el("chk-pulse-audio")
                            .map(|c| c.checked())
                            .unwrap_or(true);
                        if play_audio {
                            let freq = if beat % 4 == 0 {
                                (pulse.tone_hz * 1.25) as f32
                            } else {
                                pulse.tone_hz as f32
                            };
                            app.borrow_mut().audio_lab.schedule_beep(freq, 75.0, 0.28, 0.0);
                        }
                        dom::set_class("pulse-orb", "pulse-orb lit");
                        dom::set_text("pulse-orb", &format!("#{}", beat + 1));
                        dom::set_text("stage-flash-label", &format!("BIP #{}", beat + 1));
                        dom::set_hidden("stage-flash", false);
                    }
                }
            } else {
                let wait_s = (-rel / 1000.0).ceil() as u32;
                dom::set_text("pulse-orb", &format!("-{}s", wait_s));
            }
        }
    }

    // 4. Synchronized Reaction Test Trigger
    if let Some(ref test) = react_opt {
        if test.active && clock_locked {
            let key = (test.test_id, test.round);
            let effective_fire = test.stimulus_server_ms - personal_off;
            let already_submitted = app.borrow().reaction_submitted_round == Some(key);

            if !already_submitted {
                if server_now < effective_fire {
                    dom::set_class("reaction-pad", "reaction-pad armed");
                    dom::set_text(
                        "reaction-pad",
                        &format!("Rodada {}/{}: aguarde o sinal branco + BIP...", test.round, test.total_rounds),
                    );
                    dom::set_disabled("reaction-pad", false);
                } else {
                    let need_beep = {
                        let mut st = app.borrow_mut();
                        if st.reaction_beeped_round != Some(key) {
                            st.reaction_beeped_round = Some(key);
                            st.flash_until_client_ms = client_now + 180.0;
                            true
                        } else {
                            false
                        }
                    };
                    if need_beep {
                        app.borrow_mut().audio_lab.schedule_beep(880.0, 120.0, 0.30, 0.0);
                        dom::set_class("reaction-pad", "reaction-pad fire");
                        dom::set_text("reaction-pad", "AGORA! CLIQUE OU APERTE ESPAÇO!");
                        dom::set_disabled("reaction-pad", false);
                        dom::set_text("stage-flash-label", "AGORA!");
                        dom::set_hidden("stage-flash", false);
                    }
                }
            }
        }
    }

    // Turn off visual flash after duration
    {
        let flash_until = app.borrow().flash_until_client_ms;
        if flash_until > 0.0 && client_now > flash_until {
            app.borrow_mut().flash_until_client_ms = 0.0;
            dom::set_hidden("stage-flash", true);
            if pulse_opt.as_ref().map(|p| p.active).unwrap_or(false) {
                dom::set_class("pulse-orb", "pulse-orb");
            }
        }
    }

    // 5. Poll WASM Microphone Acoustic Clap / Shout Detector
    let mic_event = {
        let mut st = app.borrow_mut();
        if st.audio_lab.is_mic_active() {
            let trig = st.audio_lab.poll_microphone(client_now);
            let lvl = st.audio_lab.last_level;
            Some((lvl, trig))
        } else {
            None
        }
    };
    if let Some((lvl, maybe_peak)) = mic_event {
        if let Some(fill) = dom::html_el("mic-meter-fill") {
            let pct = (lvl * 220.0).min(100.0);
            let _ = fill.style().set_property("width", &format!("{:.0}%", pct));
        }
        if let Some(peak) = maybe_peak {
            // During active reaction test (after fire): clap/voice submits acoustic reaction!
            let react_fired = react_opt
                .as_ref()
                .map(|t| t.active && server_now >= (t.stimulus_server_ms - personal_off))
                .unwrap_or(false);
            if react_fired {
                submit_reaction_now(app, "acoustic");
            } else if let Some(ref pulse) = pulse_opt {
                if pulse.active && client_now - app.borrow().last_acoustic_send_ms > 350.0 {
                    let (beat_idx, off_ms) =
                        nearest_pulse_offset(pulse.epoch_server_ms, pulse.interval_ms, server_now);
                    dom::set_text(
                        "mic-last-offset",
                        &format!(
                            "Palma/voz detectada na batida #{}: {:+.1} ms (pico {:.0}%)",
                            beat_idx + 1,
                            off_ms,
                            (peak * 100.0).min(100.0)
                        ),
                    );
                    let mut st = app.borrow_mut();
                    st.last_acoustic_send_ms = client_now;
                    st.send_ws(&ClientMessage::ReportAcousticPulse {
                        beat_index: beat_idx,
                        offset_ms: off_ms,
                        peak_level: peak,
                    });
                }
            }
        }
    }

    // 6. Periodic UI, Oscilloscope & Server Telemetry Updates (~10Hz UI, ~2.2Hz WS)
    let do_ui = client_now - app.borrow().last_ui_update_ms >= 90.0;
    if do_ui {
        let (drift, rate, status, seek_lat, buf_ms, cur_ms, dur_ms, is_playing, deadband, scrubbing) = {
            let mut st = app.borrow_mut();
            st.last_ui_update_ms = client_now;
            let d = st.controller.last_drift_ms();
            if st.drift_history.len() >= 180 {
                st.drift_history.pop_front();
            }
            st.drift_history.push_back(d);
            (
                d,
                st.controller.last_rate(),
                st.controller.last_status(),
                st.controller.estimated_seek_latency_ms,
                st.buffered_ahead_ms(),
                st.current_media_ms(),
                st.current_duration_ms(),
                st.timeline.is_playing && !st.timeline.waiting_barrier,
                st.controller.config.deadband_ms,
                st.user_scrubbing,
            )
        };

        // Auto-hide floating transport bar in pure player mode after 2.8s of idle playback
        let (is_player_only, last_move) = {
            let st = app.borrow();
            (st.player_only, st.last_mouse_move_client_ms)
        };
        if is_player_only {
            let should_hide = is_playing && !scrubbing && (client_now - last_move) > 2800.0;
            if let Some(body) = dom::document().body() {
                let _ = body.class_list().toggle_with_force("controls-idle", should_hide);
            }
        }

        // Keep mobile/TV display awake while movie is actively playing
        hls_bridge::wake_lock_set_active(is_playing);

        // Topbar & Transport updates
        let (pill_cls, pill_txt) = ui::sync_status_class_and_label(status, clock_est.uncertainty_ms);
        dom::set_class("sync-status-pill", pill_cls);
        dom::set_text("sync-status-text", &pill_txt);
        dom::set_text("top-drift-val", &format!("{:+.1} ms", drift));
        dom::set_text("top-rtt-val", &format!("{:.1} ms", clock_est.last_rtt_ms));
        dom::set_text("top-rate-val", &format!("{:.3}x", rate));
        dom::set_text("btn-play-pause", if is_playing { "⏸" } else { "▶" });
        dom::set_text(
            "time-display",
            &format!("{} / {}", dom::format_time_ms(cur_ms), dom::format_time_ms(dur_ms)),
        );
        if !scrubbing && dur_ms > 0.0 {
            let frac = ((cur_ms / dur_ms) * 1000.0).clamp(0.0, 1000.0);
            dom::set_input_val("seek-slider", &(frac as u32).to_string());
        }

        // Download maximum possible in Disco Local / streaming mode:
        // Only yield while metadata hasn't arrived yet (`readyState < 1`), during the 15s barrier,
        // or during active playback when native buffer drops below 8s!
        let (native_buf, vid_ready, vid_paused, local_override, fa_open) = {
            let st = app.borrow();
            let nb = st.native_buffered_ahead_ms();
            let (rs, ps) = dom::video_el()
                .map(|v| (v.ready_state(), v.paused()))
                .unwrap_or((0, true));
            (nb, rs, ps, st.using_local_override, st.file_assistant_open)
        };
        let should_yield = local_override
            || timeline.waiting_barrier
            || vid_ready < 1
            || (is_streaming && !vid_paused && native_buf < 8_000.0 && !prefetch::is_completed());
        prefetch::set_yield(should_yield);
        prefetch::set_fast_mode(vid_paused && !timeline.waiting_barrier);

        // Zero-blink automatic swap to 100% local Blob cache once downloaded while paused
        if is_streaming && !local_override && prefetch::is_completed() && !prefetch::is_swapped() {
            if let Some(v) = dom::video_el() {
                if v.paused() && v.ready_state() >= 2 {
                    try_swap_video_to_cached_blob(app);
                }
            }
        }

        // Update background preloader status row in the sidebar buffer card
        if is_streaming {
            if local_override {
                dom::set_hidden("prefetch-status-row", false);
                dom::set_hidden("btn-swap-local-cache", true);
                dom::set_text("prefetch-status-text", "✓ Usando sua cópia local do PC (0 banda)");
            } else if prefetch::is_swapped() {
                dom::set_hidden("prefetch-status-row", false);
                dom::set_hidden("btn-swap-local-cache", true);
                dom::set_text("prefetch-status-text", "✓ 100% em buffer local");
            } else if prefetch::is_completed() {
                dom::set_hidden("prefetch-status-row", false);
                dom::set_hidden("btn-swap-local-cache", false);
                dom::set_text("prefetch-status-text", "✓ Download 100% pronto (troca ao pausar)");
            } else if hls_bridge::hls_is_active() {
                let (pct, full) = app.borrow().download_progress_and_cached();
                dom::set_hidden("prefetch-status-row", false);
                dom::set_hidden("btn-swap-local-cache", true);
                if full {
                    dom::set_text("prefetch-status-text", "✓ HLS Universal: 100% em buffer");
                } else {
                    dom::set_text(
                        "prefetch-status-text",
                        &format!("HLS Universal · {:.0}% carregado (até 30 min)", pct),
                    );
                }
            } else if prefetch::is_skipped_too_large() {
                let (pct, _) = app.borrow().download_progress_and_cached();
                dom::set_hidden("prefetch-status-row", false);
                dom::set_hidden("btn-swap-local-cache", true);
                dom::set_text(
                    "prefetch-status-text",
                    &if hls_bridge::is_low_memory() {
                        format!("Modo leve Mobile/TV ({:.0}% carregado)", pct)
                    } else {
                        format!("Arquivo > 3 GB · buffer progressivo ({:.0}%)", pct)
                    },
                );
            } else if prefetch::total_bytes() > 0.0 {
                let dl = prefetch::downloaded_bytes() as u64;
                let tot = prefetch::total_bytes() as u64;
                let pct = (dl as f64 / tot.max(1) as f64) * 100.0;
                dom::set_hidden("prefetch-status-row", false);
                dom::set_hidden("btn-swap-local-cache", true);
                let state_tag = if should_yield {
                    "aguardando buffer"
                } else if prefetch::is_active() {
                    "baixando"
                } else {
                    "pausado"
                };
                dom::set_text(
                    "prefetch-status-text",
                    &format!(
                        "↓ {} ({} / {} · {:.0}%)",
                        state_tag,
                        dom::format_bytes(dl),
                        dom::format_bytes(tot),
                        pct
                    ),
                );
            } else {
                // Keep status row visible if 1-click download button is shown
                let has_dl = dom::el("btn-download-movie-once")
                    .map(|e| !e.class_list().contains("hidden"))
                    .unwrap_or(false);
                if has_dl {
                    dom::set_hidden("prefetch-status-row", false);
                    dom::set_text("prefetch-status-text", "Arquivo pronto para baixar 1x:");
                } else {
                    dom::set_hidden("prefetch-status-row", true);
                }
            }
        } else {
            dom::set_hidden("prefetch-status-row", true);
        }

        update_assistant_launcher_button(app);
        if fa_open {
            update_file_assistant_live_progress(app);
        }

        // Telemetry grid
        dom::set_text("m-clock-offset", &format!("{:.1} ms", clock_est.offset_ms));
        dom::set_text("m-clock-unc", &format!("±{:.1} ms", clock_est.uncertainty_ms));
        dom::set_text(
            "m-rtt",
            &format!("{:.1} / {:.1} ms", clock_est.last_rtt_ms, clock_est.min_rtt_ms),
        );
        dom::set_text("m-jitter", &format!("{:.1} ms", clock_est.jitter_ms));
        dom::set_text("m-drift", &format!("{:+.1} ms", drift));
        dom::set_text("m-rate", &format!("{:.3}x", rate));
        dom::set_text("m-seek-lat", &format!("{:.0} ms", seek_lat));
        dom::set_text("m-buffer", &dom::format_buffer_duration_ms(buf_ms));

        if let Some(canvas) = dom::canvas_el("telemetry-canvas") {
            let hist = &app.borrow().drift_history;
            telemetry::draw_oscilloscope(&canvas, hist, deadband, rate);
        }
    }

    // Broadcast telemetry to room (every 250ms while filling pre-buffer barrier, else 450ms)
    let telem_interval = if timeline.waiting_barrier { 250.0 } else { 450.0 };
    if client_now - app.borrow().last_telemetry_client_ms >= telem_interval {
        let (buf_ms, dl_pct, fully_cached) = {
            let st = app.borrow();
            let b = if timeline.waiting_barrier {
                st.native_buffered_ahead_ms()
            } else {
                st.buffered_ahead_ms()
            };
            let (p, fc) = st.download_progress_and_cached();
            (b, p, fc)
        };
        let mut st = app.borrow_mut();
        st.last_telemetry_client_ms = client_now;
        let est = st.clock.estimate();
        let msg = ClientMessage::Telemetry {
            rtt_ms: est.last_rtt_ms,
            jitter_ms: est.jitter_ms,
            clock_uncertainty_ms: est.uncertainty_ms,
            drift_ms: st.controller.last_drift_ms(),
            playback_rate: st.controller.last_rate(),
            personal_offset_ms: st.controller.personal_offset_ms,
            audio_output_latency_ms: st.controller.audio_output_latency_ms,
            buffered_ahead_ms: buf_ms,
            download_progress_pct: dl_pct,
            fully_cached,
            status: st.controller.last_status(),
            local_file_matched: st.local_file_matched,
        };
        st.send_ws(&msg);
    }
}

fn load_fs_directory(app: SharedApp, path_opt: Option<String>) {
    spawn_local(async move {
        let url = match path_opt {
            Some(ref p) if !p.trim().is_empty() => {
                format!("/api/fs/browse?path={}", js_sys::encode_uri_component(p))
            }
            _ => "/api/fs/browse".into(),
        };
        match dom::fetch_json::<BrowseResp>(&url).await {
            Ok(resp) => {
                dom::set_input_val("fs-path-input", &resp.current_path);
                {
                    let mut st = app.borrow_mut();
                    st.current_fs_dir = resp.current_path.clone();
                    st.current_fs_parent = resp.parent_path.clone();
                }
                render_fs_entries(app, resp.entries);
            }
            Err(e) => {
                dom::set_html(
                    "fs-browser-list",
                    &format!(
                        r#"<div class="fs-item muted">⚠️ {}</div>"#,
                        dom::escape_html(&e)
                    ),
                );
            }
        }
    });
}

fn render_fs_entries(app: SharedApp, entries: Vec<FsEntryDto>) {
    let Some(container) = dom::el("fs-browser-list") else {
        return;
    };
    container.set_inner_html("");

    if entries.is_empty() {
        container.set_inner_html(
            r#"<div class="fs-item muted">Nenhum arquivo de mídia (.mkv, .mp4, .mpk, .srt) nesta pasta.</div>"#,
        );
        return;
    }

    for entry in entries {
        let Ok(row) = dom::document().create_element("div") else {
            continue;
        };
        row.set_class_name("fs-item");
        let icon = if entry.is_dir {
            "[DIR]"
        } else if entry.is_subtitle {
            "[SUB]"
        } else {
            "[VID]"
        };
        let meta = if entry.is_dir {
            "Pasta".into()
        } else {
            dom::format_bytes(entry.size)
        };
        row.set_inner_html(&format!(
            r#"<span class="fs-name">{} {}</span><span class="fs-meta">{}</span>"#,
            icon,
            dom::escape_html(&entry.name),
            meta
        ));

        let app_click = app.clone();
        let entry_path = entry.path.clone();
        let is_dir = entry.is_dir;
        let is_sub = entry.is_subtitle;
        let cb = Closure::wrap(Box::new(move || {
            if is_dir {
                load_fs_directory(app_click.clone(), Some(entry_path.clone()));
            } else if is_sub {
                attach_local_subtitle_path(app_click.clone(), entry_path.clone());
            } else {
                load_local_media_path(app_click.clone(), entry_path.clone(), false);
            }
        }) as Box<dyn FnMut()>);
        let _ = row.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();

        let _ = container.append_child(&row);
    }
}

fn load_local_media_path(app: SharedApp, file_path: String, use_compat: bool) {
    let (room_id, host_token) = {
        let st = app.borrow();
        (st.room_id.clone(), st.host_token.clone().unwrap_or_default())
    };
    if host_token.is_empty() {
        dom::show_toast("Somente o Host pode carregar mídia.", true);
        return;
    }

    #[derive(Serialize)]
    struct Req {
        host_token: String,
        file_path: String,
        use_ffmpeg_compat: bool,
    }

    spawn_local(async move {
        let url = format!("/api/rooms/{}/media/local-path", room_id);
        let body = Req {
            host_token,
            file_path,
            use_ffmpeg_compat: use_compat,
        };
        match dom::post_json::<Req, MediaDescriptor>(&url, &body).await {
            Ok(_) => {}
            Err(e) => dom::show_toast(&e, true),
        }
    });
}

fn attach_local_subtitle_path(app: SharedApp, file_path: String) {
    let (room_id, host_token) = {
        let st = app.borrow();
        (st.room_id.clone(), st.host_token.clone().unwrap_or_default())
    };
    #[derive(Serialize)]
    struct Req {
        host_token: String,
        file_path: String,
    }
    spawn_local(async move {
        let url = format!("/api/rooms/{}/subtitles/local-path", room_id);
        match dom::post_json::<Req, serde_json::Value>(
            &url,
            &Req {
                host_token,
                file_path,
            },
        )
        .await
        {
            Ok(_) => dom::show_toast("Legenda sincronizada adicionada à sala!", false),
            Err(e) => dom::show_toast(&e, true),
        }
    });
}

async fn inspect_browser_file_in_wasm(
    file: &File,
) -> Result<(String, u64, String, String, sync_core::MediaInspection), String> {
    let file_size = file.size() as u64;
    let file_name = file.name();

    let head_len = (file_size as f64).min(262_144.0);
    let head_blob = file
        .slice_with_f64_and_f64(0.0, head_len)
        .map_err(|_| "Erro ao ler cabeçalho do arquivo")?;
    let head_ab = JsFuture::from(head_blob.array_buffer())
        .await
        .map_err(|_| "Erro ao ler bytes do cabeçalho")?;
    let head = js_sys::Uint8Array::new(&head_ab).to_vec();

    let tail_start = ((file_size as f64) - 262_144.0).max(0.0);
    let tail_blob = file
        .slice_with_f64_and_f64(tail_start, file_size as f64)
        .map_err(|_| "Erro ao ler final do arquivo")?;
    let tail_ab = JsFuture::from(tail_blob.array_buffer())
        .await
        .map_err(|_| "Erro ao ler bytes finais")?;
    let tail = js_sys::Uint8Array::new(&tail_ab).to_vec();

    let fingerprint = compute_media_fingerprint(file_size, &head, &tail);
    let head_fingerprint = compute_media_fingerprint(file_size, &head, &[]);
    let inspection = inspect_media_slices(&file_name, &head, &tail);
    Ok((file_name, file_size, fingerprint, head_fingerprint, inspection))
}

fn wire_all_events(app: SharedApp) {
    // 1. Create Room (Host — Voice Call or Streamer Mode)
    if let Some(sel) = dom::el("create-room-mode") {
        let cb = Closure::wrap(Box::new(move || {
            let is_streamer = dom::select_el("create-room-mode")
                .map(|s| s.value() == "streamer")
                .unwrap_or(false);
            dom::set_hidden("streamer-live-url-group", !is_streamer);
        }) as Box<dyn FnMut()>);
        let _ = sel.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-create-room") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            app_c.borrow_mut().audio_lab.ensure_context();
            let nick = dom::input_val("create-nick").trim().to_string();
            let room_name = dom::input_val("create-room-name").trim().to_string();
            let password = {
                let p = dom::input_val("create-password").trim().to_string();
                if p.is_empty() { None } else { Some(p) }
            };
            let mode = match dom::select_el("create-room-mode")
                .map(|s| s.value())
                .as_deref()
            {
                Some("streamer") => RoomMode::Streamer,
                _ => RoomMode::VoiceCall,
            };
            let streamer_live_url = if mode == RoomMode::Streamer {
                let u = dom::input_val("create-streamer-live-url").trim().to_string();
                if u.is_empty() { None } else { Some(u) }
            } else {
                None
            };
            let app_inner = app_c.clone();
            spawn_local(async move {
                #[derive(Serialize)]
                struct CreateReq {
                    room_name: String,
                    password: Option<String>,
                    mode: RoomMode,
                    streamer_live_url: Option<String>,
                }
                match dom::post_json::<CreateReq, CreateRoomResp>(
                    "/api/rooms",
                    &CreateReq {
                        room_name,
                        password: password.clone(),
                        mode,
                        streamer_live_url,
                    },
                )
                .await
                {
                    Ok(resp) => {
                        dom::session_set(
                            &format!("cinesync_host_token_{}", resp.room_id),
                            &resp.host_token,
                        );
                        connect_room(
                            app_inner,
                            resp.room_id,
                            if nick.is_empty() {
                                if mode == RoomMode::Streamer {
                                    "Streamer".into()
                                } else {
                                    "Host".into()
                                }
                            } else {
                                nick
                            },
                            Some(resp.host_token),
                            password,
                        );
                    }
                    Err(e) => dom::show_toast(&format!("Erro criando sala: {}", e), true),
                }
            });
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // 2. Join Room (Guest or returning Host)
    if let Some(btn) = dom::el("btn-join-room") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            app_c.borrow_mut().audio_lab.ensure_context();
            let code = dom::input_val("join-room-code").trim().to_ascii_uppercase();
            if code.is_empty() {
                dom::show_toast("Digite o código da sala.", true);
                return;
            }
            let nick = dom::input_val("join-nick").trim().to_string();
            let password = {
                let p = dom::input_val("join-password").trim().to_string();
                if p.is_empty() { None } else { Some(p) }
            };
            let saved_token = dom::session_get(&format!("cinesync_host_token_{}", code));
            connect_room(
                app_c.clone(),
                code,
                if nick.is_empty() { "Convidado".into() } else { nick },
                saved_token,
                password,
            );
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // 3. Invite Base Selector + Copy Invite Link + Custom Public Tunnel URL
    if let Some(sel) = dom::el("invite-base-select") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            update_invite_link_from_select(&app_c);
        }) as Box<dyn FnMut()>);
        let _ = sel.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-copy-invite") {
        let cb = Closure::wrap(Box::new(move || {
            let link = dom::input_val("invite-link-input");
            if link.is_empty() {
                return;
            }
            let clip = dom::window().navigator().clipboard();
            let p = clip.write_text(&link);
            spawn_local(async move {
                match JsFuture::from(p).await {
                    Ok(_) => dom::show_toast("Link de convite copiado!", false),
                    Err(_) => {
                        if let Some(inp) = dom::input_el("invite-link-input") {
                            inp.select();
                        }
                        dom::show_toast("Selecione e copie o link no campo acima.", false);
                    }
                }
            });
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-set-public-url") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let url = dom::input_val("custom-public-url").trim().trim_end_matches('/').to_string();
            dom::storage_set("cinesync_public_url", &url);
            app_c.borrow_mut().custom_public_url = if url.is_empty() { None } else { Some(url) };
            refresh_invite_link_options(&app_c);
            dom::show_toast("Link de convite atualizado com sua URL pública!", false);
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // Single smart topbar Invite Link button (copies public link, or auto-opens tunnel + copies if Host on localhost!)
    if let Some(btn) = dom::el("btn-invite-smart") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let (has_public, can_auto_tunnel) = {
                let st = app_c.borrow();
                let has_pub = st
                    .custom_public_url
                    .as_deref()
                    .map(|s| !s.is_empty())
                    .unwrap_or(false);
                let is_local_host = st.role == PeerRole::Host
                    && st
                        .server_info
                        .as_ref()
                        .map(|i| i.is_local_request)
                        .unwrap_or(false);
                let tunnel_ready = st
                    .server_info
                    .as_ref()
                    .and_then(|i| i.tunnel_status.as_ref())
                    .map(|t| t.cloudflared_available || t.ssh_available)
                    .unwrap_or(false);
                (has_pub, is_local_host && tunnel_ready)
            };

            if has_public || !can_auto_tunnel {
                copy_invite_link_now();
            } else {
                trigger_start_public_tunnel(app_c.clone());
            }
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // Open pure Player-Only view in a new tab (mutes original tab to prevent double audio!)
    for id in ["btn-popout-player", "btn-popout-transport"] {
        if let Some(btn) = dom::el(id) {
            let app_c = app.clone();
            let cb = Closure::wrap(Box::new(move || {
                open_player_only_tab(&app_c);
            }) as Box<dyn FnMut()>);
            let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
            cb.forget();
        }
    }

    // One-click automatic public tunnel inside Sala tab
    if let Some(btn) = dom::el("btn-start-tunnel") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            trigger_start_public_tunnel(app_c.clone());
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-stop-tunnel") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let app_inner = app_c.clone();
            spawn_local(async move {
                match dom::post_json::<serde_json::Value, TunnelStatusDto>(
                    "/api/tunnel/stop",
                    &serde_json::json!({}),
                )
                .await
                {
                    Ok(st) => {
                        app_inner.borrow_mut().custom_public_url = None;
                        dom::set_input_val("custom-public-url", "");
                        apply_tunnel_status_ui(&app_inner, &st, false);
                        refresh_invite_link_options(&app_inner);
                        dom::show_toast("Túnel público encerrado.", false);
                    }
                    Err(e) => dom::show_toast(&e, true),
                }
            });
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // 4. Leave Room
    if let Some(btn) = dom::el("btn-leave-room") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let was_tv = {
                let mut st = app_c.borrow_mut();
                st.intentional_leave = true;
                if let Some(ws) = st.ws.take() {
                    let _ = ws.close();
                }
                st.audio_lab.disable_microphone();
                st.room_id.clear();
                st.tv_mode
            };
            hls_bridge::hls_destroy();
            hls_bridge::wake_lock_set_active(false);
            if let Some(v) = dom::video_el() {
                let _ = v.pause();
                let _ = v.remove_attribute("src");
                v.load();
            }
            yt::unload();
            prefetch::reset();
            dom::set_hidden("youtube-player-wrap", true);
            dom::set_hidden("room-view", true);
            if was_tv {
                dom::set_hidden("tv-join-view", false);
                load_tv_active_rooms(app_c.clone());
            } else {
                dom::set_hidden("lobby-view", false);
            }
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // Smart TV quick-join screen controls (/tv)
    if let Some(btn) = dom::el("btn-tv-join") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let code = dom::input_val("tv-room-code");
            enter_tv_room(app_c.clone(), code);
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }
    if let Some(inp) = dom::el("tv-room-code") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move |e: KeyboardEvent| {
            if e.key() == "Enter" {
                let code = dom::input_val("tv-room-code");
                enter_tv_room(app_c.clone(), code);
            }
        }) as Box<dyn FnMut(KeyboardEvent)>);
        let _ = inp.add_event_listener_with_callback("keydown", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // 5. Synchronized Play / Pause / Seek / Speed / Volume / Subtitles / Fullscreen
    if let Some(btn) = dom::el("btn-play-pause") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            toggle_play_pause(&app_c);
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-resync-now") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let client_now = dom::perf_now();
            let (is_calib, is_yt, target_ms, should_play, base_rate, drift_before_ms) = {
                let mut st = app_c.borrow_mut();
                st.audio_lab.ensure_context();
                st.autoplay_blocked = false;
                // Trigger an immediate fresh NTP clock ping so offset stays razor sharp
                st.ping_seq += 1;
                let seq = st.ping_seq;
                st.last_ping_client_ms = client_now;
                st.send_ws(&ClientMessage::ClockPing {
                    seq,
                    t0_client_ms: client_now,
                });

                let now_s = st.clock.client_to_server_ms(client_now);
                let viewer_delay_ms = st.active_viewer_live_delay_ms();
                let (eff_tl, eff_now) = if viewer_delay_ms > 50.0 {
                    let (dtl, _) = evaluate_delayed_timeline(
                        &st.timeline_history,
                        &st.timeline,
                        now_s,
                        viewer_delay_ms,
                    );
                    (dtl, now_s - viewer_delay_ms)
                } else {
                    (st.timeline.clone(), now_s)
                };

                let raw_target = st.controller.target_media_ms(&eff_tl, eff_now);
                let actual = st.current_media_ms();
                let should_play = eff_tl.is_playing && !eff_tl.waiting_barrier;
                let lead = if should_play {
                    st.controller.estimated_seek_latency_ms * eff_tl.playback_rate
                } else {
                    0.0
                };
                st.controller.mark_manual_resync(client_now);
                st.seek_requested_at_ms = Some(client_now);
                st.last_rate_set_client_ms = client_now;
                (
                    st.is_calibration_mode(),
                    st.is_youtube_mode(),
                    (raw_target + lead).max(0.0),
                    should_play,
                    eff_tl.playback_rate,
                    actual - raw_target,
                )
            };

            let target_sec = (target_ms / 1000.0).max(0.0);
            if is_calib {
                let mut st = app_c.borrow_mut();
                st.calib_media_ms = target_ms;
                st.calib_playing = should_play;
                st.calib_rate = base_rate;
            } else if is_yt {
                yt::seek_to(target_sec);
                yt::set_rate(base_rate);
                if should_play {
                    yt::play();
                } else {
                    yt::pause();
                }
            } else if let Some(v) = dom::video_el() {
                let dur = v.duration();
                let clamped_sec = if dur.is_finite() && dur > 0.2 {
                    target_sec.min((dur - 0.05).max(0.0))
                } else {
                    target_sec
                };
                if hls_bridge::hls_is_active() {
                    hls_bridge::hls_nudge_stall(clamped_sec);
                }
                v.set_current_time(clamped_sec);
                v.set_playback_rate(base_rate);
                if should_play {
                    attempt_video_play(&app_c, &v, client_now);
                } else if !v.paused() {
                    let _ = v.pause();
                }
            }

            if drift_before_ms.abs() >= 25.0 {
                dom::show_toast(
                    &format!("Re-sync aplicado (corrigido {:+.0} ms)!", drift_before_ms),
                    false,
                );
            } else {
                dom::show_toast(
                    &format!("Já estava sincronizado ({:+.0} ms)!", drift_before_ms),
                    false,
                );
            }
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(slider) = dom::el("seek-slider") {
        let app_down = app.clone();
        let on_in = Closure::wrap(Box::new(move || {
            app_down.borrow_mut().user_scrubbing = true;
        }) as Box<dyn FnMut()>);
        let _ = slider.add_event_listener_with_callback("input", on_in.as_ref().unchecked_ref());
        on_in.forget();

        let app_ch = app.clone();
        let on_ch = Closure::wrap(Box::new(move || {
            let frac = dom::input_el("seek-slider")
                .map(|i| i.value_as_number() / 1000.0)
                .unwrap_or(0.0);
            let mut st = app_ch.borrow_mut();
            st.user_scrubbing = false;
            if !st.can_control() {
                dom::show_toast("Apenas o Host pode avançar/voltar.", true);
                return;
            }
            let dur = st.current_duration_ms();
            if dur > 0.0 {
                let target_ms = (frac * dur).clamp(0.0, dur);
                let resume = st.timeline.is_playing;
                st.send_ws(&ClientMessage::RequestSeek {
                    media_ms: target_ms,
                    resume_playing: resume,
                });
            }
        }) as Box<dyn FnMut()>);
        let _ = slider.add_event_listener_with_callback("change", on_ch.as_ref().unchecked_ref());
        on_ch.forget();
    }

    if let Some(sel) = dom::el("speed-select") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let rate = dom::select_el("speed-select")
                .and_then(|s| s.value().parse::<f64>().ok())
                .unwrap_or(1.0);
            let st = app_c.borrow();
            if !st.can_control() {
                dom::show_toast("Apenas o Host pode mudar a velocidade.", true);
                return;
            }
            st.send_ws(&ClientMessage::RequestRate { playback_rate: rate });
        }) as Box<dyn FnMut()>);
        let _ = sel.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(vol) = dom::el("volume-slider") {
        let cb = Closure::wrap(Box::new(move || {
            let v = dom::input_el("volume-slider")
                .map(|i| i.value_as_number())
                .unwrap_or(0.9);
            if let Some(vid) = dom::video_el() {
                vid.set_muted(v <= 0.001);
                vid.set_volume(v.clamp(0.0, 1.0));
            }
            yt::set_volume((v * 100.0).clamp(0.0, 100.0));
        }) as Box<dyn FnMut()>);
        let _ = vol.add_event_listener_with_callback("input", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-mute-toggle") {
        let cb = Closure::wrap(Box::new(move || {
            if let Some(vid) = dom::video_el() {
                let next_muted = !vid.muted();
                vid.set_muted(next_muted);
                dom::set_text("btn-mute-toggle", if next_muted { "Mudo" } else { "Som" });
            }
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(sel) = dom::el("audio-track-select") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let idx = dom::select_el("audio-track-select")
                .and_then(|s| s.value().parse::<usize>().ok())
                .unwrap_or(0);
            let st = app_c.borrow();
            if st.role != PeerRole::Host {
                dom::show_toast("Somente o Host pode trocar o canal de áudio.", true);
                return;
            }
            st.send_ws(&ClientMessage::SelectAudioTrack {
                audio_track_index: idx,
            });
        }) as Box<dyn FnMut()>);
        let _ = sel.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(sel) = dom::el("subtitle-select") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let chosen = dom::select_el("subtitle-select")
                .and_then(|s| s.value().parse::<i32>().ok())
                .unwrap_or(-1);
            app_c.borrow_mut().selected_subtitle_idx = chosen;
            if chosen < 0 {
                dom::storage_set("cinesync_sub_pref", "off");
            } else {
                dom::storage_set("cinesync_sub_pref", &chosen.to_string());
            }
            apply_selected_subtitle_track(chosen);
        }) as Box<dyn FnMut()>);
        let _ = sel.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // Host Subtitle Timing Synchronization Nudge Buttons (-2s / -500ms / -100ms / 0ms / +100ms / +500ms / +2s)
    if let Ok(sub_nudges) = dom::document().query_selector_all(".sub-nudge") {
        for i in 0..sub_nudges.length() {
            if let Some(node) = sub_nudges.item(i) {
                if let Ok(btn) = node.dyn_into::<web_sys::Element>() {
                    let delta: f64 = btn
                        .get_attribute("data-delta")
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0.0);
                    let app_c = app.clone();
                    let cb = Closure::wrap(Box::new(move || {
                        let st = app_c.borrow();
                        if st.role != PeerRole::Host {
                            dom::show_toast("Somente o Host pode sincronizar a legenda.", true);
                            return;
                        }
                        let next = if delta == 0.0 {
                            0.0
                        } else {
                            (st.subtitle_offset_ms + delta).clamp(-60_000.0, 60_000.0)
                        };
                        st.send_ws(&ClientMessage::SetSubtitleOffset { offset_ms: next });
                    }) as Box<dyn FnMut()>);
                    let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
                    cb.forget();
                }
            }
        }
    }

    // Smart TV quick audio delay preset cycle (0ms -> +120ms -> +180ms -> +220ms -> +260ms)
    if let Some(btn) = dom::el("btn-tv-offset") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let presets = [0.0_f64, 120.0, 180.0, 220.0, 260.0];
            let next_val = {
                let mut st = app_c.borrow_mut();
                let cur = st.controller.personal_offset_ms;
                let idx = presets
                    .iter()
                    .position(|&p| (p - cur).abs() < 15.0)
                    .map(|i| (i + 1) % presets.len())
                    .unwrap_or(1);
                let v = presets[idx];
                st.controller.personal_offset_ms = v;
                v
            };
            apply_personal_offset_ui(next_val);
            dom::show_toast(&format!("Compensação de áudio da TV: {:+.0} ms", next_val), false);
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-toggle-compat") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let media = {
                let mut st = app_c.borrow_mut();
                st.use_compat_stream = !st.use_compat_stream;
                st.media.clone()
            };
            apply_media_to_stage(&app_c, media.as_ref());
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-fullscreen") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            toggle_fullscreen(app_c.borrow().player_only);
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // Wake floating controls on mouse move / click in pure player mode
    for ev_name in ["mousemove", "mousedown"] {
        let app_m = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let is_po = {
                let mut st = app_m.borrow_mut();
                st.last_mouse_move_client_ms = dom::perf_now();
                st.player_only
            };
            if is_po {
                if let Some(body) = dom::document().body() {
                    let _ = body.class_list().remove_1("controls-idle");
                }
            }
        }) as Box<dyn FnMut()>);
        let _ = dom::window().add_event_listener_with_callback(ev_name, cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // Double-click video to toggle fullscreen
    if let Some(video) = dom::video_el() {
        let app_fs = app.clone();
        let on_dbl = Closure::wrap(Box::new(move || {
            toggle_fullscreen(app_fs.borrow().player_only);
        }) as Box<dyn FnMut()>);
        let _ = video.add_event_listener_with_callback("dblclick", on_dbl.as_ref().unchecked_ref());
        on_dbl.forget();
    }

    // Video element seeked, waiting, error, loadeddata, playing events
    if let Some(video) = dom::video_el() {
        let app_s = app.clone();
        let on_seeked = Closure::wrap(Box::new(move || {
            let now = dom::perf_now();
            let should_resume = {
                let mut st = app_s.borrow_mut();
                if let Some(req_at) = st.seek_requested_at_ms.take() {
                    st.controller.record_seek_duration(now - req_at);
                }
                let server_now = st.clock.client_to_server_ms(now);
                let delay = st.active_viewer_live_delay_ms();
                let eff_tl = if delay > 50.0 {
                    evaluate_delayed_timeline(&st.timeline_history, &st.timeline, server_now, delay).0
                } else {
                    st.timeline.clone()
                };
                eff_tl.is_playing && !eff_tl.waiting_barrier
            };
            if should_resume {
                if let Some(v) = dom::video_el() {
                    if v.paused() && v.ready_state() >= 2 {
                        attempt_video_play(&app_s, &v, now);
                    }
                }
            }
        }) as Box<dyn FnMut()>);
        let _ = video.add_event_listener_with_callback("seeked", on_seeked.as_ref().unchecked_ref());
        on_seeked.forget();

        let app_w = app.clone();
        let on_waiting = Closure::wrap(Box::new(move || {
            // If 100% local cache is already downloaded, swap immediately instead of stalling!
            if prefetch::is_completed() && !prefetch::is_swapped() {
                try_swap_video_to_cached_blob(&app_w);
                return;
            }
            let now = dom::perf_now();
            let st = app_w.borrow();
            // Do NOT fire a room-wide PeerBuffering during our own sync-recovery seek!
            let recent_self_seek = st
                .seek_requested_at_ms
                .map(|t| (now - t) < 1500.0)
                .unwrap_or(false);
            if recent_self_seek {
                return;
            }
            if st.timeline.is_playing && !st.timeline.waiting_barrier {
                let pos = st.current_media_ms();
                st.send_ws(&ClientMessage::PeerBuffering { media_ms: pos });
            }
        }) as Box<dyn FnMut()>);
        let _ = video.add_event_listener_with_callback("waiting", on_waiting.as_ref().unchecked_ref());
        on_waiting.forget();

        let app_st = app.clone();
        let on_stalled = Closure::wrap(Box::new(move || {
            if prefetch::is_completed() && !prefetch::is_swapped() {
                try_swap_video_to_cached_blob(&app_st);
                return;
            }
            if hls_bridge::hls_is_active() {
                if let Some(v) = dom::video_el() {
                    let cur = v.current_time();
                    if cur.is_finite() {
                        hls_bridge::hls_nudge_stall(cur);
                    }
                }
            }
        }) as Box<dyn FnMut()>);
        let _ = video.add_event_listener_with_callback("stalled", on_stalled.as_ref().unchecked_ref());
        on_stalled.forget();

        let app_err = app.clone();
        let on_error = Closure::wrap(Box::new(move || {
            let Some(v) = dom::video_el() else { return };
            // Ignore empty/removed src resets when room has no video, leaving room, or using YouTube/Calibration
            if !hls_bridge::hls_is_active()
                && v.get_attribute("src").as_deref().unwrap_or("").trim().is_empty()
            {
                return;
            }
            {
                let st = app_err.borrow();
                if st.media.is_none() || st.is_calibration_mode() || st.is_youtube_mode() {
                    return;
                }
            }
            let (code, raw_msg) = v
                .error()
                .map(|e| (e.code(), e.message()))
                .unwrap_or((0, String::new()));

            let (title, mut detail, show_compat) = {
                let mut st = app_err.borrow_mut();
                st.video_error_visible = true;
                let (m_title, m_codecs, can_compat) = match st.media {
                    Some(ref m) => {
                        let vc = if m.inspection.video_codecs.is_empty() {
                            "—".into()
                        } else {
                            m.inspection.video_codecs.join(", ")
                        };
                        let ac = if m.inspection.audio_codecs.is_empty() {
                            "—".into()
                        } else {
                            m.inspection.audio_codecs.join(", ")
                        };
                        let compat = m.ffmpeg_available
                            && m.compat_stream_url.is_some()
                            && !st.use_compat_stream;
                        (
                            m.title.clone(),
                            format!("{} | Vídeo: {} | Áudio: {}", m.inspection.container, vc, ac),
                            compat,
                        )
                    }
                    None => ("Mídia".into(), String::new(), false),
                };

                let is_local_mkv_firefox = hls_bridge::is_firefox()
                    && st
                        .media
                        .as_ref()
                        .map(|m| {
                            (m.mode == MediaSourceMode::LocalFileSync || st.using_local_override)
                                && is_firefox_local_incompatible(&m.file_name, &m.inspection)
                        })
                        .unwrap_or(false);

                let base_reason: String = if is_local_mkv_firefox {
                    "O Firefox não consegue reproduzir arquivos .mkv / .avi diretamente do computador (modo Arquivo Local 0 Banda), porque o Firefox não possui decodificador nativo de Matroska. Soluções: (1) Abra este link no Chrome, Edge ou Brave; OU (2) Peça ao Host para carregar no modo 'Disco Local' ou 'Enviar Arquivo (1x)', onde o CineSync ativa o Modo Universal (HLS) compatível com Firefox.".into()
                } else {
                    match code {
                        1 => "O carregamento do vídeo foi interrompido pelo navegador.".into(),
                        2 => "Erro de rede ao baixar o vídeo do servidor do Host. Confira se a janela do servidor (CMD) e o túnel público continuam abertos.".into(),
                        3 => "Erro ao decodificar este arquivo (arquivo corrompido ou codec incompatível com este navegador).".into(),
                        4 => "Formato ou codec não suportado por este navegador (ex: .mkv no Firefox, .avi, vídeo HEVC/H.265 ou H.264 10-bit). Tente abrir no Chrome/Edge, converter para MP4 (H.264 + AAC) ou ativar o Modo Universal (HLS).".into(),
                        _ => "O navegador não conseguiu carregar ou reproduzir este arquivo.".into(),
                    }
                };
                let mut full_detail = base_reason;
                if !m_codecs.is_empty() {
                    full_detail.push_str(&format!(" [{}]", m_codecs));
                }
                if !raw_msg.is_empty() {
                    full_detail.push_str(&format!(" ({})", raw_msg));
                }
                (format!("Falha ao reproduzir: {}", m_title), full_detail, can_compat)
            };

            if code == 4 && detail.is_empty() {
                detail = "Formato não suportado pelo navegador.".into();
            }
            dom::set_text("stage-error-title", &title);
            dom::set_text("stage-error-detail", &detail);
            dom::set_hidden("btn-error-compat", !show_compat);
            dom::set_hidden("stage-buffer-overlay", true);
            dom::set_hidden("stage-error-overlay", false);
        }) as Box<dyn FnMut()>);
        let _ = video.add_event_listener_with_callback("error", on_error.as_ref().unchecked_ref());
        on_error.forget();

        // Fatal HLS error listener from window.__cinesyncHls
        let app_herr = app.clone();
        let on_hls_err = Closure::wrap(Box::new(move |e: Event| {
            let detail_raw = Reflect::get(&e, &JsValue::from_str("detail"))
                .ok()
                .and_then(|v| v.as_string())
                .unwrap_or_else(|| "Falha ao carregar stream HLS.".into());
            let title = {
                let mut st = app_herr.borrow_mut();
                st.video_error_visible = true;
                st.media
                    .as_ref()
                    .map(|m| format!("Falha ao reproduzir (HLS): {}", m.title))
                    .unwrap_or_else(|| "Falha ao reproduzir stream HLS".into())
            };
            dom::set_text("stage-error-title", &title);
            dom::set_text(
                "stage-error-detail",
                &format!(
                    "O stream universal FFmpeg/HLS falhou ({}). Confira se o arquivo é válido e se o servidor do Host continua aberto.",
                    detail_raw
                ),
            );
            dom::set_hidden("btn-error-compat", true);
            dom::set_hidden("stage-buffer-overlay", true);
            dom::set_hidden("stage-error-overlay", false);
        }) as Box<dyn FnMut(Event)>);
        let _ = video.add_event_listener_with_callback(
            "cinesync-hls-error",
            on_hls_err.as_ref().unchecked_ref(),
        );
        on_hls_err.forget();

        for ready_ev in ["loadedmetadata", "loadeddata", "canplay"] {
            let app_ok = app.clone();
            let on_ready = Closure::wrap(Box::new(move || {
                let restore = {
                    let mut st = app_ok.borrow_mut();
                    st.video_error_visible = false;
                    st.pending_blob_restore.take()
                };
                dom::set_hidden("stage-error-overlay", true);

                if let Some((cur, rate, was_playing)) = restore {
                    if let Some(v) = dom::video_el() {
                        if cur.is_finite() && cur > 0.05 {
                            v.set_current_time(cur);
                        }
                        v.set_playback_rate(rate);
                        if was_playing {
                            attempt_video_play(&app_ok, &v, dom::perf_now());
                        }
                    }
                }

                // Detect audio-only black-screen (e.g., HEVC / H.264 10-bit MKV where Chrome decodes audio but videoWidth == 0)
                if let Some(v) = dom::video_el() {
                    let src = v.src();
                    if !src.is_empty() && v.ready_state() >= 2 && v.video_width() == 0 && v.video_height() == 0 {
                        let (should_warn, is_audio_only_ext) = {
                            let mut st = app_ok.borrow_mut();
                            let is_audio = st
                                .media
                                .as_ref()
                                .map(|m| {
                                    let f = m.file_name.to_ascii_lowercase();
                                    f.ends_with(".mp3")
                                        || f.ends_with(".flac")
                                        || f.ends_with(".wav")
                                        || f.ends_with(".mka")
                                        || f.ends_with(".ogg")
                                })
                                .unwrap_or(false);
                            if !is_audio && st.audio_only_warned_src != src {
                                st.audio_only_warned_src = src;
                                (true, false)
                            } else {
                                (false, is_audio)
                            }
                        };
                        if should_warn && !is_audio_only_ext {
                            dom::show_toast(
                                "Aviso: este navegador não suporta o codec de vídeo deste arquivo (ex: HEVC/H.265 ou H.264 10-bit) — somente o áudio pode tocar. Converta para MP4 H.264 8-bit ou use Edge/Chrome compatível.",
                                true,
                            );
                        }
                    }
                }
            }) as Box<dyn FnMut()>);
            let _ = video.add_event_listener_with_callback(ready_ev, on_ready.as_ref().unchecked_ref());
            on_ready.forget();
        }

        let app_pl = app.clone();
        let on_playing = Closure::wrap(Box::new(move || {
            {
                let mut st = app_pl.borrow_mut();
                st.video_error_visible = false;
                st.autoplay_blocked = false;
            }
            dom::set_hidden("stage-error-overlay", true);
            dom::set_hidden("stage-autoplay-overlay", true);
        }) as Box<dyn FnMut()>);
        let _ = video.add_event_listener_with_callback("playing", on_playing.as_ref().unchecked_ref());
        on_playing.forget();
    }

    if let Some(btn) = dom::el("btn-retry-video") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let media = {
                let mut st = app_c.borrow_mut();
                st.video_error_visible = false;
                st.media.clone()
            };
            dom::set_hidden("stage-error-overlay", true);
            apply_media_to_stage(&app_c, media.as_ref());
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-error-compat") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let media = {
                let mut st = app_c.borrow_mut();
                st.use_compat_stream = true;
                st.video_error_visible = false;
                st.media.clone()
            };
            dom::set_hidden("stage-error-overlay", true);
            apply_media_to_stage(&app_c, media.as_ref());
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-unlock-autoplay") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            {
                let mut st = app_c.borrow_mut();
                st.autoplay_blocked = false;
                st.audio_lab.ensure_context();
            }
            dom::set_hidden("stage-autoplay-overlay", true);
            if let Some(v) = dom::video_el() {
                let vol = dom::input_el("volume-slider")
                    .map(|i| i.value_as_number())
                    .unwrap_or(0.9);
                if vol > 0.001 {
                    v.set_muted(false);
                    v.set_volume(vol.clamp(0.0, 1.0));
                }
                let _ = v.play();
            }
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // 6. Host Media Panel Tabs & Actions
    wire_tab_group(".ptab", "data-mtab", "mtab-");
    wire_tab_group(".stab", "data-stab", "stab-");

    if let Some(btn) = dom::el("btn-fs-up") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let parent = app_c.borrow().current_fs_parent.clone();
            if let Some(p) = parent {
                load_fs_directory(app_c.clone(), Some(p));
            }
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-fs-go") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let p = dom::input_val("fs-path-input");
            load_fs_directory(app_c.clone(), Some(p));
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-fs-load-direct") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let p = dom::input_val("fs-path-input");
            if p.trim().is_empty() {
                dom::show_toast("Informe o caminho de um arquivo .mkv / .mp4 / .mpk.", true);
                return;
            }
            let lower = p.to_ascii_lowercase();
            if lower.ends_with(".srt") || lower.ends_with(".vtt") {
                attach_local_subtitle_path(app_c.clone(), p);
            } else {
                load_local_media_path(app_c.clone(), p, false);
            }
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // Remote Link Loader (YouTube / Google Drive / Direct URL)
    if let Some(btn) = dom::el("btn-load-remote-link") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            trigger_load_remote_link(app_c.clone());
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }
    if let Some(inp) = dom::el("remote-link-input") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move |e: KeyboardEvent| {
            if e.key() == "Enter" {
                trigger_load_remote_link(app_c.clone());
            }
        }) as Box<dyn FnMut(KeyboardEvent)>);
        let _ = inp.add_event_listener_with_callback("keydown", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-upload-file") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let Some(inp) = dom::input_el("upload-file-input") else { return };
            let Some(files) = inp.files() else { return };
            let Some(file) = files.get(0) else {
                dom::show_toast("Selecione um arquivo primeiro.", true);
                return;
            };
            let (room_id, auth_token) = {
                let st = app_c.borrow();
                (st.room_id.clone(), st.media_auth_token().unwrap_or_default())
            };
            if auth_token.is_empty() {
                dom::show_toast(
                    "Apenas o Host ou o Fornecedor de Mídia autorizado pode enviar arquivos.",
                    true,
                );
                return;
            }
            dom::set_text(
                "upload-status",
                &format!(
                    "Enviando {} ({})... aguarde concluir.",
                    file.name(),
                    dom::format_bytes(file.size() as u64)
                ),
            );
            spawn_local(async move {
                let Ok(form) = FormData::new() else { return };
                let _ = form.append_with_blob_and_filename("file", &file, &file.name());
                let opts = RequestInit::new();
                opts.set_method("POST");
                opts.set_mode(RequestMode::Cors);
                opts.set_body(&form);
                let url = format!(
                    "/api/rooms/{}/media/upload?host_token={}",
                    room_id,
                    js_sys::encode_uri_component(&auth_token)
                );
                let Ok(req) = Request::new_with_str_and_init(&url, &opts) else { return };
                match JsFuture::from(dom::window().fetch_with_request(&req)).await {
                    Ok(resp_val) => {
                        let resp: Response = resp_val.unchecked_into();
                        if resp.ok() {
                            dom::set_text("upload-status", "Enviado com sucesso!");
                        } else {
                            let err_txt = match resp.text() {
                                Ok(p) => JsFuture::from(p)
                                    .await
                                    .ok()
                                    .and_then(|v| v.as_string())
                                    .unwrap_or_default(),
                                Err(_) => String::new(),
                            };
                            let msg = if err_txt.trim().is_empty() {
                                format!("Erro HTTP {} ao enviar arquivo.", resp.status())
                            } else {
                                format!("Erro ao enviar: {}", err_txt.trim())
                            };
                            dom::set_text("upload-status", &msg);
                            dom::show_toast(&msg, true);
                        }
                    }
                    Err(_) => {
                        let msg = "Erro de rede no upload (verifique se o servidor ainda está aberto).";
                        dom::set_text("upload-status", msg);
                        dom::show_toast(msg, true);
                    }
                }
            });
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // Local-file sync (Host selects local file without upload)
    if let Some(inp) = dom::el("host-local-file-input") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let Some(i) = dom::input_el("host-local-file-input") else { return };
            let Some(file) = i.files().and_then(|l| l.get(0)) else { return };
            i.set_value("");
            let app_inner = app_c.clone();
            spawn_local(async move {
                match inspect_browser_file_in_wasm(&file).await {
                    Ok((file_name, file_size, fingerprint, _, inspection)) => {
                        if hls_bridge::is_firefox()
                            && is_firefox_local_incompatible(&file_name, &inspection)
                        {
                            dom::show_toast(
                                "Aviso Firefox: o Firefox não abre .mkv/.mov PCM no modo Arquivo Local (0 Banda). Use 'Disco Local' ou 'Enviar Arquivo (1x)' para ativar o Modo Universal (HLS)!",
                                true,
                            );
                        }
                        let obj_url = Url::create_object_url_with_blob(&file).ok();
                        {
                            let mut st = app_inner.borrow_mut();
                            if let Some(old) = st.local_object_url.take() {
                                let _ = Url::revoke_object_url(&old);
                            }
                            st.local_object_url = obj_url;
                            st.local_file_fingerprint = Some(fingerprint.clone());
                            st.local_file_matched = Some(true);
                            st.send_ws(&ClientMessage::SetLocalSyncMedia {
                                title: file_name.clone(),
                                file_name,
                                file_size,
                                fingerprint,
                                duration_ms: None,
                                inspection,
                            });
                        }
                    }
                    Err(e) => dom::show_toast(&e, true),
                }
            });
        }) as Box<dyn FnMut()>);
        let _ = inp.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // Local-file sync (Guest picks matching local file & verifies via Guided Assistant)
    if let Some(inp) = dom::el("guest-local-file-input") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let Some(i) = dom::input_el("guest-local-file-input") else { return };
            let Some(file) = i.files().and_then(|l| l.get(0)) else { return };
            i.set_value("");
            open_file_assistant(&app_c);
            handle_assistant_file_picked(app_c.clone(), file);
        }) as Box<dyn FnMut()>);
        let _ = inp.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // Manual "Estou Pronto" Ready-Check button right inside the Buffer / Download panel
    if let Some(btn) = dom::el("btn-toggle-user-ready") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let next_ready = {
                let mut st = app_c.borrow_mut();
                st.user_ready = !st.user_ready;
                st.send_ws(&ClientMessage::SetUserReady {
                    ready: st.user_ready,
                });
                st.user_ready
            };
            dom::show_toast(
                if next_ready {
                    "Você marcou que está PRONTO ✓"
                } else {
                    "Status de Pronto desmarcado."
                },
                false,
            );
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // Guided Visual File & 100% Download Assistant Overlay controls
    for open_id in [
        "btn-open-file-assistant",
        "btn-empty-open-assistant",
        "btn-stage-open-local-assistant",
        "btn-guest-open-assistant",
    ] {
        if let Some(btn) = dom::el(open_id) {
            let app_c = app.clone();
            let cb = Closure::wrap(Box::new(move || {
                open_file_assistant(&app_c);
            }) as Box<dyn FnMut()>);
            let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
            cb.forget();
        }
    }

    for close_id in ["btn-close-file-assistant", "btn-fa-continue-watching"] {
        if let Some(btn) = dom::el(close_id) {
            let app_c = app.clone();
            let cb = Closure::wrap(Box::new(move || {
                close_file_assistant(&app_c);
            }) as Box<dyn FnMut()>);
            let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
            cb.forget();
        }
    }

    // Click backdrop outside .fa-modal closes overlay cleanly
    if let Some(overlay) = dom::el("file-assistant-overlay") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move |e: Event| {
            let clicked_backdrop = e
                .target()
                .and_then(|t| t.dyn_into::<web_sys::Element>().ok())
                .map(|el| el.id() == "file-assistant-overlay")
                .unwrap_or(false);
            if clicked_backdrop {
                close_file_assistant(&app_c);
            }
        }) as Box<dyn FnMut(Event)>);
        let _ = overlay.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-fa-copy-name") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let fname = app_c
                .borrow()
                .media
                .as_ref()
                .map(|m| m.file_name.clone())
                .unwrap_or_default();
            if fname.is_empty() {
                return;
            }
            let clip = dom::window().navigator().clipboard();
            let p = clip.write_text(&fname);
            spawn_local(async move {
                if JsFuture::from(p).await.is_ok() {
                    dom::show_toast(
                        "Nome do arquivo copiado! Você pode colar na pesquisa da pasta Downloads.",
                        false,
                    );
                }
            });
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-fa-enable-auto-dl") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            if let Some(chk) = dom::input_el("chk-full-prefetch") {
                chk.set_checked(true);
            }
            dom::storage_set("cinesync_full_prefetch", "1");
            prefetch::set_enabled(true);
            update_file_assistant_live_progress(&app_c);
            dom::show_toast("Download automático 100% ativado!", false);
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-fa-swap-now") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            try_swap_video_to_cached_blob(&app_c);
            update_file_assistant_live_progress(&app_c);
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-fa-download-pc") {
        let cb = Closure::wrap(Box::new(move || {
            dom::set_hidden("fa-download-started-tip", false);
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-fa-host-upload") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            app_c.borrow_mut().fa_host_mode_upload = true;
            sync_file_assistant_layout(&app_c);
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-fa-host-local") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            app_c.borrow_mut().fa_host_mode_upload = false;
            sync_file_assistant_layout(&app_c);
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-fa-back-to-stream") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let media = {
                let mut st = app_c.borrow_mut();
                st.using_local_override = false;
                st.local_file_matched = None;
                st.media.clone()
            };
            apply_media_to_stage(&app_c, media.as_ref());
            sync_file_assistant_layout(&app_c);
            dom::show_toast("Voltando para o stream do servidor.", false);
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(inp) = dom::el("fa-file-input") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let Some(i) = dom::input_el("fa-file-input") else { return };
            let Some(file) = i.files().and_then(|l| l.get(0)) else { return };
            i.set_value("");
            handle_assistant_file_picked(app_c.clone(), file);
        }) as Box<dyn FnMut()>);
        let _ = inp.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-fa-confirm-watch") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            {
                let mut st = app_c.borrow_mut();
                if !st.user_ready {
                    st.user_ready = true;
                    st.send_ws(&ClientMessage::SetUserReady { ready: true });
                }
            }
            close_file_assistant(&app_c);
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-fa-repick") {
        let cb = Closure::wrap(Box::new(move || {
            if let Some(inp) = dom::el("fa-file-input") {
                if let Ok(he) = inp.dyn_into::<web_sys::HtmlElement>() {
                    he.click();
                }
            }
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-fa-use-anyway") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let pending = app_c.borrow_mut().pending_local_choice.take();
            if let Some((obj_url, file_name, _file_size, fingerprint, matched)) = pending {
                activate_chosen_local_file(&app_c, obj_url, file_name, fingerprint, matched);
                {
                    let mut st = app_c.borrow_mut();
                    if !st.user_ready {
                        st.user_ready = true;
                        st.send_ws(&ClientMessage::SetUserReady { ready: true });
                    }
                }
                close_file_assistant(&app_c);
                dom::show_toast("Arquivo local carregado! Confira se está na mesma cena do grupo.", false);
            }
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    wire_drop_target(&app, "fa-dropzone", false);
    wire_drop_target(&app, "stage-box", true);

    // Load Calibration Pattern (both quick button & tab button)
    for id in ["btn-load-calibration", "btn-quick-calibration"] {
        if let Some(btn) = dom::el(id) {
            let app_c = app.clone();
            let cb = Closure::wrap(Box::new(move || {
                let mut st = app_c.borrow_mut();
                st.audio_lab.ensure_context();
                let lat = st.audio_lab.measured_output_latency_ms();
                st.controller.audio_output_latency_ms = lat;
                dom::set_text(
                    "webaudio-latency-label",
                    &format!("Latência WebAudio detectada: {:.1} ms", lat),
                );
                st.send_ws(&ClientMessage::SetCalibrationMedia);
            }) as Box<dyn FnMut()>);
            let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
            cb.forget();
        }
    }

    // 7. Voice-Call Sync Lab Controls (Offset Slider, Nudges, WebAudio, Pulse, Mic, Reaction, Stress)
    if let Some(slider) = dom::el("offset-slider") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let val = dom::input_el("offset-slider")
                .map(|i| i.value_as_number())
                .unwrap_or(0.0);
            app_c.borrow_mut().controller.personal_offset_ms = val;
            apply_personal_offset_ui(val);
        }) as Box<dyn FnMut()>);
        let _ = slider.add_event_listener_with_callback("input", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Ok(nudges) = dom::document().query_selector_all(".offset-nudge") {
        for i in 0..nudges.length() {
            if let Some(node) = nudges.item(i) {
                if let Ok(btn) = node.dyn_into::<web_sys::Element>() {
                    let delta: f64 = btn
                        .get_attribute("data-delta")
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0.0);
                    let app_c = app.clone();
                    let cb = Closure::wrap(Box::new(move || {
                        let new_val = {
                            let mut st = app_c.borrow_mut();
                            let v = if delta == 0.0 {
                                0.0
                            } else {
                                (st.controller.personal_offset_ms + delta).clamp(-500.0, 500.0)
                            };
                            st.controller.personal_offset_ms = v;
                            v
                        };
                        apply_personal_offset_ui(new_val);
                    }) as Box<dyn FnMut()>);
                    let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
                    cb.forget();
                }
            }
        }
    }

    if let Some(btn) = dom::el("btn-apply-webaudio-lat") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let lat = {
                let mut st = app_c.borrow_mut();
                let l = st.audio_lab.measured_output_latency_ms();
                st.controller.audio_output_latency_ms = l;
                let snapped = (l / 5.0).round() * 5.0;
                if l >= 1.0 {
                    st.controller.personal_offset_ms = snapped;
                }
                (l, snapped)
            };
            if lat.0 < 1.0 {
                dom::set_text(
                    "webaudio-latency-label",
                    "Latência WebAudio ocultada pelo navegador (Brave/Firefox) — ajuste manualmente",
                );
                dom::show_toast(
                    "Este navegador oculta a latência WebAudio (comum no Brave/Firefox). Use o slider ou o Teste de Reação.",
                    false,
                );
            } else {
                dom::set_text(
                    "webaudio-latency-label",
                    &format!("Latência WebAudio detectada: {:.1} ms", lat.0),
                );
                apply_personal_offset_ui(lat.1);
                dom::show_toast(
                    &format!("Compensação WebAudio ({:+.0}ms) aplicada!", lat.1),
                    false,
                );
            }
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-start-pulse") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let mut st = app_c.borrow_mut();
            let lat = st.audio_lab.measured_output_latency_ms();
            st.controller.audio_output_latency_ms = lat;
            dom::set_text(
                "webaudio-latency-label",
                &format!("Latência WebAudio detectada: {:.1} ms", lat),
            );
            st.send_ws(&ClientMessage::SetSyncPulse {
                active: true,
                interval_ms: Some(2000.0),
                tone_hz: Some(1000.0),
                total_beats: Some(30),
            });
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-stop-pulse") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            app_c.borrow().send_ws(&ClientMessage::SetSyncPulse {
                active: false,
                interval_ms: None,
                tone_hz: None,
                total_beats: None,
            });
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-toggle-mic") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let is_on = app_c.borrow().audio_lab.is_mic_active();
            if is_on {
                app_c.borrow_mut().audio_lab.disable_microphone();
                dom::set_text("btn-toggle-mic", "Ativar Detector de Palma/Voz (Mic)");
                dom::set_hidden("mic-meter-wrap", true);
            } else {
                let app_inner = app_c.clone();
                spawn_local(async move {
                    // Enable mic via temporary local AudioLab? Better: enable directly via helper without holding borrow across await!
                    let res = enable_mic_async(app_inner.clone()).await;
                    match res {
                        Ok(()) => {
                            dom::set_text("btn-toggle-mic", "Desativar Detector de Palma/Voz");
                            dom::set_hidden("mic-meter-wrap", false);
                            dom::show_toast(
                                "Detector acústico WASM ativo! Bata palma ou diga 'JÁ!' no BIP.",
                                false,
                            );
                        }
                        Err(e) => dom::show_toast(&e, true),
                    }
                });
            }
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-start-reaction") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let mut st = app_c.borrow_mut();
            st.audio_lab.ensure_context();
            st.reaction_beeped_round = None;
            st.reaction_submitted_round = None;
            st.send_ws(&ClientMessage::StartReactionTest { total_rounds: 3 });
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-next-reaction") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            app_c.borrow().send_ws(&ClientMessage::NextReactionRound);
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-stop-reaction") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            app_c.borrow().send_ws(&ClientMessage::StopReactionTest);
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(pad) = dom::el("reaction-pad") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            submit_reaction_now(&app_c, "manual");
        }) as Box<dyn FnMut()>);
        let _ = pad.add_event_listener_with_callback("mousedown", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-start-stress") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            app_c.borrow_mut().audio_lab.ensure_context();
            app_c.borrow().send_ws(&ClientMessage::StartStressTest);
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // 8. Host Room Settings (checkboxes, min pre-buffer selector, and force-start barrier button)
    for id in ["chk-guests-control", "chk-auto-buffer", "min-buffer-select"] {
        if let Some(el) = dom::el(id) {
            let app_c = app.clone();
            let cb = Closure::wrap(Box::new(move || {
                let mut settings = app_c.borrow().settings.clone();
                settings.guests_can_control = dom::input_el("chk-guests-control")
                    .map(|c| c.checked())
                    .unwrap_or(false);
                settings.auto_pause_on_buffer = dom::input_el("chk-auto-buffer")
                    .map(|c| c.checked())
                    .unwrap_or(true);
                settings.min_buffer_secs = dom::select_el("min-buffer-select")
                    .and_then(|s| s.value().parse::<f64>().ok())
                    .unwrap_or(15.0)
                    .clamp(0.0, 60.0);
                app_c.borrow().send_ws(&ClientMessage::UpdateSettings { settings });
            }) as Box<dyn FnMut()>);
            let _ = el.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref());
            cb.forget();
        }
    }

    if let Some(btn) = dom::el("btn-force-play-barrier") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            app_c.borrow().send_ws(&ClientMessage::ForceReleaseBarrier);
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // Continuous background full-file preloader controls
    if let Some(chk) = dom::el("chk-full-prefetch") {
        let cb = Closure::wrap(Box::new(move || {
            let on = dom::input_el("chk-full-prefetch")
                .map(|c| c.checked())
                .unwrap_or(true);
            dom::storage_set("cinesync_full_prefetch", if on { "1" } else { "0" });
            prefetch::set_enabled(on);
            dom::show_toast(
                if on {
                    "Download contínuo em 2º plano ativado."
                } else {
                    "Download contínuo em 2º plano pausado."
                },
                false,
            );
        }) as Box<dyn FnMut()>);
        let _ = chk.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-swap-local-cache") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            try_swap_video_to_cached_blob(&app_c);
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // 9. Chat & Quick Emoji Reactions
    if let Some(btn) = dom::el("btn-send-chat") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            send_chat_from_input(&app_c);
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }
    if let Some(inp) = dom::el("chat-input") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move |e: KeyboardEvent| {
            if e.key() == "Enter" {
                send_chat_from_input(&app_c);
            }
        }) as Box<dyn FnMut(KeyboardEvent)>);
        let _ = inp.add_event_listener_with_callback("keydown", cb.as_ref().unchecked_ref());
        cb.forget();
    }
    if let Ok(chips) = dom::document().query_selector_all(".react-chip") {
        for i in 0..chips.length() {
            if let Some(node) = chips.item(i) {
                if let Ok(btn) = node.dyn_into::<web_sys::Element>() {
                    let emoji = btn.get_attribute("data-emoji").unwrap_or_default();
                    let app_c = app.clone();
                    let cb = Closure::wrap(Box::new(move || {
                        let st = app_c.borrow();
                        let pos = st.current_media_ms();
                        st.send_ws(&ClientMessage::SendChat {
                            text: emoji.clone(),
                            media_ms: Some(pos),
                        });
                    }) as Box<dyn FnMut()>);
                    let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
                    cb.forget();
                }
            }
        }
    }

    // Streamer Mode Controls (Live Marker, Viewer Heard Button, Group/Viewer Delay Nudges, Live Embed)
    if let Some(btn) = dom::el("btn-trigger-live-marker") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            app_c.borrow().send_ws(&ClientMessage::TriggerLiveMarker);
            dom::show_toast(
                "Sinal disparado! Diga 'JÁ!' ou 'BOTÃO!' na sua live agora.",
                false,
            );
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Some(btn) = dom::el("btn-viewer-heard-marker") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            viewer_click_heard_marker(&app_c);
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Ok(btns) = dom::document().query_selector_all(".group-delay-set") {
        for i in 0..btns.length() {
            if let Some(node) = btns.item(i) {
                if let Ok(el) = node.dyn_into::<web_sys::Element>() {
                    let ms: f64 = el
                        .get_attribute("data-ms")
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0.0);
                    let app_c = app.clone();
                    let cb = Closure::wrap(Box::new(move || {
                        app_c
                            .borrow()
                            .send_ws(&ClientMessage::SetManualGroupDelay { delay_ms: ms });
                    }) as Box<dyn FnMut()>);
                    let _ = el.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
                    cb.forget();
                }
            }
        }
    }

    if let Ok(btns) = dom::document().query_selector_all(".group-delay-nudge") {
        for i in 0..btns.length() {
            if let Some(node) = btns.item(i) {
                if let Ok(el) = node.dyn_into::<web_sys::Element>() {
                    let delta: f64 = el
                        .get_attribute("data-delta")
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0.0);
                    let app_c = app.clone();
                    let cb = Closure::wrap(Box::new(move || {
                        let next = {
                            let st = app_c.borrow();
                            let cur = st
                                .live_marker
                                .as_ref()
                                .and_then(|m| m.consensus_delay_ms)
                                .unwrap_or(0.0);
                            (cur + delta).clamp(0.0, 600_000.0)
                        };
                        app_c
                            .borrow()
                            .send_ws(&ClientMessage::SetManualGroupDelay { delay_ms: next });
                    }) as Box<dyn FnMut()>);
                    let _ = el.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
                    cb.forget();
                }
            }
        }
    }

    if let Some(chk) = dom::el("chk-follow-group-delay") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let on = dom::input_el("chk-follow-group-delay")
                .map(|c| c.checked())
                .unwrap_or(true);
            app_c.borrow_mut().follow_group_delay = on;
            update_live_marker_ui(&app_c);
        }) as Box<dyn FnMut()>);
        let _ = chk.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    if let Ok(btns) = dom::document().query_selector_all(".viewer-delay-nudge") {
        for i in 0..btns.length() {
            if let Some(node) = btns.item(i) {
                if let Ok(el) = node.dyn_into::<web_sys::Element>() {
                    let delta: f64 = el
                        .get_attribute("data-delta")
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0.0);
                    let app_c = app.clone();
                    let cb = Closure::wrap(Box::new(move || {
                        {
                            let mut st = app_c.borrow_mut();
                            if delta == 0.0 {
                                st.viewer_delay_nudge_ms = 0.0;
                            } else {
                                st.viewer_delay_nudge_ms =
                                    (st.viewer_delay_nudge_ms + delta).clamp(-120_000.0, 120_000.0);
                            }
                        }
                        update_live_marker_ui(&app_c);
                    }) as Box<dyn FnMut()>);
                    let _ = el.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
                    cb.forget();
                }
            }
        }
    }

    if let Some(btn) = dom::el("btn-toggle-live-embed") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let (open_now, url_opt) = {
                let mut st = app_c.borrow_mut();
                st.live_embed_open = !st.live_embed_open;
                (st.live_embed_open, st.streamer_live_url.clone())
            };
            let hostname = dom::window()
                .location()
                .hostname()
                .unwrap_or_else(|_| "localhost".into());
            if let Some((lbl, embed_url)) = url_opt
                .as_deref()
                .and_then(|u| parse_live_embed_url(u, &hostname))
            {
                if open_now {
                    if let Some(iframe) = dom::el("streamer-live-iframe") {
                        let _ = iframe.set_attribute("src", &embed_url);
                    }
                    dom::set_hidden("streamer-live-iframe-wrap", false);
                    dom::set_text("btn-toggle-live-embed", &format!("Fechar {}", lbl));
                } else {
                    if let Some(iframe) = dom::el("streamer-live-iframe") {
                        let _ = iframe.remove_attribute("src");
                    }
                    dom::set_hidden("streamer-live-iframe-wrap", true);
                    dom::set_text("btn-toggle-live-embed", &format!("Abrir {} aqui", lbl));
                }
            }
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }

    // 10. Global Keyboard & Smart TV Remote Control handler (Space, MediaPlayPause, TV HUD wake)
    let app_key = app.clone();
    let on_key = Closure::wrap(Box::new(move |e: KeyboardEvent| {
        let code = e.code();
        let key = e.key();

        let (in_room, is_tv) = {
            let mut st = app_key.borrow_mut();
            if st.player_only {
                st.last_mouse_move_client_ms = dom::perf_now();
            }
            (!st.room_id.is_empty(), st.tv_mode)
        };
        if is_tv {
            if let Some(body) = dom::document().body() {
                let _ = body.class_list().remove_1("controls-idle");
            }
        }
        if !in_room {
            return;
        }

        if key == "Escape" && app_key.borrow().file_assistant_open {
            e.prevent_default();
            close_file_assistant(&app_key);
            return;
        }

        if key == "MediaPlayPause" {
            e.prevent_default();
            toggle_play_pause(&app_key);
            return;
        }
        if code != "Space" {
            return;
        }
        if let Some(active) = dom::document().active_element() {
            let tag = active.tag_name();
            if tag == "INPUT" || tag == "TEXTAREA" || tag == "SELECT" {
                return;
            }
        }
        let (live_marker_armed, react_active) = {
            let st = app_key.borrow();
            let armed = st.room_mode == RoomMode::Streamer
                && st.role != PeerRole::Host
                && st
                    .live_marker
                    .as_ref()
                    .map(|m| m.marker_id > st.last_clicked_marker_id)
                    .unwrap_or(false);
            let react = st.reaction_test.as_ref().map(|t| t.active).unwrap_or(false);
            (armed, react)
        };
        e.prevent_default();
        if live_marker_armed {
            viewer_click_heard_marker(&app_key);
        } else if react_active {
            submit_reaction_now(&app_key, "manual");
        } else {
            toggle_play_pause(&app_key);
        }
    }) as Box<dyn FnMut(KeyboardEvent)>);
    let _ = dom::window().add_event_listener_with_callback("keydown", on_key.as_ref().unchecked_ref());
    on_key.forget();
}

async fn enable_mic_async(app: SharedApp) -> Result<(), String> {
    // Take AudioLab out across the await point so RefCell is never held during getUserMedia!
    let mut lab = std::mem::take(&mut app.borrow_mut().audio_lab);
    let res = lab.enable_microphone().await;
    app.borrow_mut().audio_lab = lab;
    res
}

fn toggle_play_pause(app: &SharedApp) {
    let mut st = app.borrow_mut();
    st.audio_lab.ensure_context();
    if !st.can_control() {
        dom::show_toast("Apenas o Host pode pausar ou dar play.", true);
        return;
    }
    if st.media.is_none() {
        dom::show_toast("Carregue uma mídia ou o Padrão de Calibração primeiro.", true);
        return;
    }
    let pos = st.current_media_ms();
    if st.timeline.is_playing {
        st.send_ws(&ClientMessage::RequestPause { media_ms: pos });
    } else {
        st.send_ws(&ClientMessage::RequestPlay {
            media_ms: pos,
            playback_rate: Some(st.timeline.playback_rate),
        });
    }
}

fn send_chat_from_input(app: &SharedApp) {
    let text = dom::input_val("chat-input").trim().to_string();
    if text.is_empty() {
        return;
    }
    dom::set_input_val("chat-input", "");
    let st = app.borrow();
    let pos = st.current_media_ms();
    st.send_ws(&ClientMessage::SendChat {
        text,
        media_ms: Some(pos),
    });
}

fn wire_tab_group(selector: &'static str, attr: &'static str, prefix: &'static str) {
    let Ok(nodes) = dom::document().query_selector_all(selector) else {
        return;
    };
    for i in 0..nodes.length() {
        let Some(node) = nodes.item(i) else { continue };
        let Ok(btn) = node.dyn_into::<web_sys::Element>() else { continue };
        let target = btn.get_attribute(attr).unwrap_or_default();
        let cb = Closure::wrap(Box::new(move |_e: Event| {
            if let Ok(all) = dom::document().query_selector_all(selector) {
                for j in 0..all.length() {
                    if let Some(n) = all.item(j) {
                        if let Ok(b) = n.dyn_into::<web_sys::Element>() {
                            let k = b.get_attribute(attr).unwrap_or_default();
                            let active = k == target;
                            let _ = b.class_list().toggle_with_force("active", active);
                            dom::set_hidden(&format!("{}{}", prefix, k), !active);
                        }
                    }
                }
            }
        }) as Box<dyn FnMut(Event)>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
        cb.forget();
    }
}

fn apply_tunnel_status_ui(app: &SharedApp, st: &TunnelStatusDto, copy_invite: bool) {
    if st.active {
        let provider = st.provider.as_deref().unwrap_or("Túnel");
        if let Some(ref url) = st.public_url {
            dom::set_text(
                "tunnel-status-text",
                &format!("✓ Ativo ({}): {}", provider, url),
            );
            dom::set_input_val("custom-public-url", url);
            app.borrow_mut().custom_public_url = Some(url.clone());
        } else {
            dom::set_text("tunnel-status-text", &st.status_text);
        }
        dom::set_hidden("btn-start-tunnel", true);
        dom::set_hidden("btn-stop-tunnel", false);
        dom::set_disabled("btn-invite-smart", false);
        dom::set_disabled("btn-start-tunnel", false);
        refresh_invite_link_options(app);

        if copy_invite {
            copy_invite_link_now();
        }
    } else {
        dom::set_text("tunnel-status-text", &st.status_text);
        dom::set_hidden("btn-start-tunnel", false);
        dom::set_hidden("btn-stop-tunnel", true);
        dom::set_text("btn-invite-smart", "Link de Convite");
        dom::set_disabled("btn-invite-smart", false);
        dom::set_disabled("btn-start-tunnel", false);
    }
}

fn copy_invite_link_now() {
    let link = dom::input_val("invite-link-input");
    if link.is_empty() {
        dom::show_toast("Link de convite indisponível.", true);
        return;
    }
    let clip = dom::window().navigator().clipboard();
    let p = clip.write_text(&link);
    let link_display = link.clone();
    spawn_local(async move {
        match JsFuture::from(p).await {
            Ok(_) => {
                dom::set_text("btn-invite-smart", "Convite Copiado ✓");
                dom::show_toast(&format!("Convite copiado: {}", link_display), false);
                let cb = Closure::once(Box::new(move || {
                    dom::set_text("btn-invite-smart", "Link de Convite");
                }) as Box<dyn FnOnce()>);
                let _ = dom::window().set_timeout_with_callback_and_timeout_and_arguments_0(
                    cb.as_ref().unchecked_ref(),
                    2200,
                );
                cb.forget();
            }
            Err(_) => {
                dom::show_toast(&format!("Copie o link na aba Sala: {}", link_display), false);
            }
        }
    });
}

fn open_player_only_tab(app: &SharedApp) {
    let (room_id, nick, host_token, password) = {
        let st = app.borrow();
        (
            st.room_id.clone(),
            st.nick.clone(),
            st.host_token.clone(),
            st.password.clone(),
        )
    };
    if room_id.is_empty() {
        return;
    }
    let origin = dom::window()
        .location()
        .origin()
        .unwrap_or_else(|_| "http://127.0.0.1:3000".into());
    let player_nick = format!("{} (Player)", nick);
    let mut url = format!(
        "{}/?room={}&view=player&nick={}",
        origin.trim_end_matches('/'),
        room_id,
        js_sys::encode_uri_component(&player_nick)
    );

    let mut hash_parts = Vec::new();
    if let Some(ht) = host_token.filter(|s| !s.is_empty()) {
        hash_parts.push(format!("ht={}", js_sys::encode_uri_component(&ht)));
    }
    if let Some(pw) = password.filter(|s| !s.is_empty()) {
        hash_parts.push(format!("pw={}", js_sys::encode_uri_component(&pw)));
    }
    if !hash_parts.is_empty() {
        url.push('#');
        url.push_str(&hash_parts.join("&"));
    }

    let _ = dom::window().open_with_url_and_target(&url, "_blank");

    // Mute the control tab automatically so audio doesn't play twice!
    if let Some(v) = dom::video_el() {
        v.set_muted(true);
    }
    yt::set_volume(0.0);
    dom::set_input_val("volume-slider", "0");
    dom::show_toast(
        "Player aberto em nova aba (áudio silenciado nesta aba para evitar eco).",
        false,
    );
}

fn toggle_fullscreen(player_only: bool) {
    let doc = dom::document();
    if doc.fullscreen_element().is_some() {
        doc.exit_fullscreen();
        return;
    }
    let Some(video) = dom::video_el() else {
        return;
    };
    if player_only {
        if let Some(root) = doc.document_element() {
            hls_bridge::enter_fullscreen(&root, &video);
            return;
        }
    }
    if let Some(stage) = dom::el("stage-box") {
        hls_bridge::enter_fullscreen(&stage, &video);
    }
}

fn trigger_start_public_tunnel(app: SharedApp) {
    dom::set_disabled("btn-invite-smart", true);
    dom::set_disabled("btn-start-tunnel", true);
    dom::set_text("btn-invite-smart", "Gerando link...");
    dom::set_text(
        "tunnel-status-text",
        "Abrindo túnel HTTPS (Cloudflare / SSH)... aguarde ~3 segundos.",
    );

    spawn_local(async move {
        match dom::post_json::<serde_json::Value, TunnelStatusDto>(
            "/api/tunnel/start",
            &serde_json::json!({}),
        )
        .await
        {
            Ok(st) => {
                apply_tunnel_status_ui(&app, &st, true);
            }
            Err(e) => {
                dom::set_disabled("btn-invite-smart", false);
                dom::set_disabled("btn-start-tunnel", false);
                dom::set_text("btn-invite-smart", "Link de Convite");
                dom::set_text("tunnel-status-text", &format!("Erro: {}", e));
                // Fallback: copy local LAN link so user still gets a working invite link
                copy_invite_link_now();
                dom::show_toast(&format!("Túnel falhou ({}); link local copiado.", e), true);
            }
        }
    });
}

fn trigger_load_remote_link(app: SharedApp) {
    let url_val = dom::input_val("remote-link-input").trim().to_string();
    if url_val.is_empty() {
        dom::show_toast("Cole um link do YouTube, Google Drive ou URL direta de vídeo.", true);
        return;
    }
    let (room_id, auth_token) = {
        let st = app.borrow();
        (st.room_id.clone(), st.media_auth_token().unwrap_or_default())
    };
    if auth_token.is_empty() {
        dom::show_toast(
            "Somente o Host ou o Fornecedor de Mídia autorizado pode carregar links na sala.",
            true,
        );
        return;
    }

    dom::set_disabled("btn-load-remote-link", true);
    dom::set_text("btn-load-remote-link", "Carregando...");
    dom::set_text(
        "remote-link-status",
        "Verificando link e inspecionando formato/codecs...",
    );

    #[derive(Serialize)]
    struct LinkReq {
        host_token: String,
        url: String,
    }

    spawn_local(async move {
        let endpoint = format!("/api/rooms/{}/media/link", room_id);
        let res = dom::post_json::<LinkReq, MediaDescriptor>(
            &endpoint,
            &LinkReq {
                host_token: auth_token,
                url: url_val,
            },
        )
        .await;

        dom::set_disabled("btn-load-remote-link", false);
        dom::set_text("btn-load-remote-link", "Carregar na Sala");

        match res {
            Ok(desc) => {
                dom::set_text(
                    "remote-link-status",
                    &format!("✓ Carregado: {} ({})", desc.title, desc.inspection.container),
                );
            }
            Err(e) => {
                dom::set_text("remote-link-status", &format!("Erro: {}", e));
                dom::show_toast(&e, true);
            }
        }
    });
}

fn attempt_video_play(app: &SharedApp, video: &web_sys::HtmlVideoElement, client_now: f64) {
    {
        let mut st = app.borrow_mut();
        if st.autoplay_blocked || (client_now - st.last_play_attempt_client_ms) < 500.0 {
            return;
        }
        st.last_play_attempt_client_ms = client_now;
    }
    if let Ok(promise) = video.play() {
        let app_p = app.clone();
        spawn_local(async move {
            match JsFuture::from(promise).await {
                Ok(_) => {
                    app_p.borrow_mut().autoplay_blocked = false;
                    dom::set_hidden("stage-autoplay-overlay", true);
                }
                Err(err) => {
                    let name = Reflect::get(&err, &JsValue::from_str("name"))
                        .ok()
                        .and_then(|v| v.as_string())
                        .unwrap_or_default();
                    if name == "NotAllowedError" {
                        app_p.borrow_mut().autoplay_blocked = true;
                        dom::set_hidden("stage-autoplay-overlay", false);
                    }
                }
            }
        });
    }
}

fn try_swap_video_to_cached_blob(app: &SharedApp) {
    if !prefetch::is_completed() || prefetch::is_swapped() {
        return;
    }
    let url = prefetch::blob_url();
    if url.is_empty() {
        return;
    }
    let Some(v) = dom::video_el() else {
        return;
    };
    let cur = v.current_time();
    let was_playing = !v.paused();
    let rate = v.playback_rate();
    prefetch::mark_swapped();
    app.borrow_mut().pending_blob_restore = Some((cur, rate, was_playing));

    v.set_src(&url);
    v.load();
    dom::show_toast(
        "Filme 100% em buffer local. Seek instantâneo sem depender da rede.",
        false,
    );
}

// ===================== GUIDED VISUAL FILE & 100% DOWNLOAD ASSISTANT =====================

fn is_firefox_local_incompatible(file_name: &str, inspection: &sync_core::MediaInspection) -> bool {
    let lower = file_name.to_ascii_lowercase();
    let cont = inspection.container.to_ascii_lowercase();
    let is_mkv_or_avi = lower.ends_with(".mkv")
        || lower.ends_with(".mpk")
        || lower.ends_with(".avi")
        || cont.contains("matroska")
        || cont.contains("mkv")
        || cont.contains("avi");
    let is_mov_audio_bad = (lower.ends_with(".mov") || cont.contains("quicktime"))
        && (inspection.needs_audio_transcode || !inspection.firefox_native_likely);
    is_mkv_or_avi || is_mov_audio_bad || inspection.needs_audio_transcode
}

fn non_video_file_hint(file_name: &str) -> Option<&'static str> {
    let lower = file_name.to_ascii_lowercase();
    if lower.ends_with(".zip") || lower.ends_with(".rar") || lower.ends_with(".7z") {
        return Some("Este é um arquivo compactado (.zip/.rar). Clique com botão direito nele na pasta Downloads → \"Extrair tudo\" e depois escolha o arquivo de vídeo que estava lá dentro.");
    }
    if lower.ends_with(".srt") || lower.ends_with(".vtt") || lower.ends_with(".ass") || lower.ends_with(".ssa") {
        return Some("Este arquivo é uma legenda, não o vídeo do filme. Procure o arquivo maior (geralmente .mp4 ou .mkv) na pasta Downloads.");
    }
    if lower.ends_with(".pdf")
        || lower.ends_with(".txt")
        || lower.ends_with(".doc")
        || lower.ends_with(".docx")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".png")
        || lower.ends_with(".gif")
        || lower.ends_with(".exe")
        || lower.ends_with(".msi")
        || lower.ends_with(".bat")
        || lower.ends_with(".lnk")
    {
        return Some("Este arquivo não é um vídeo. Procure na pasta Downloads um arquivo terminado em .mp4, .mkv, .webm ou .mov com o tamanho mostrado acima.");
    }
    None
}

fn update_assistant_launcher_button(app: &SharedApp) {
    let (media_opt, has_local, local_override, can_supply, dl_pct, fully_cached) = {
        let st = app.borrow();
        let (p, fc) = st.download_progress_and_cached();
        (
            st.media.clone(),
            st.local_object_url.is_some(),
            st.using_local_override,
            st.can_supply_media(),
            p,
            fc,
        )
    };
    let Some(m) = media_opt else {
        dom::set_hidden("btn-open-file-assistant", !can_supply);
        dom::set_class("btn-open-file-assistant", "btn btn-ghost btn-sm assistant-launch-btn");
        dom::set_text("btn-open-file-assistant", "📂 Escolher ou Arrastar Filme");
        return;
    };
    match m.mode {
        MediaSourceMode::LocalFileSync => {
            dom::set_hidden("btn-open-file-assistant", false);
            if has_local {
                dom::set_class("btn-open-file-assistant", "btn btn-ghost btn-sm assistant-launch-btn");
                dom::set_text("btn-open-file-assistant", "✓ Arquivo local pronto · Trocar");
            } else {
                dom::set_class("btn-open-file-assistant", "btn btn-primary btn-sm assistant-launch-btn attention");
                dom::set_text("btn-open-file-assistant", "📂 Escolher Arquivo do Filme");
            }
        }
        MediaSourceMode::HostStream
        | MediaSourceMode::HostFfmpegCompat
        | MediaSourceMode::RemoteProxy => {
            dom::set_hidden("btn-open-file-assistant", false);
            dom::set_class("btn-open-file-assistant", "btn btn-ghost btn-sm assistant-launch-btn");
            if local_override {
                dom::set_text("btn-open-file-assistant", "✓ Cópia do PC ativa · Opções");
            } else if fully_cached {
                dom::set_text("btn-open-file-assistant", "✓ 100% baixado · Baixar / Arquivo");
            } else if dl_pct > 1.0 {
                dom::set_text(
                    "btn-open-file-assistant",
                    &format!("📂 Baixando {:.0}% · Assistente 100%", dl_pct),
                );
            } else {
                dom::set_text("btn-open-file-assistant", "📂 Assistente: Baixar 100% / Arquivo");
            }
        }
        _ => {
            dom::set_hidden("btn-open-file-assistant", true);
        }
    }
}

fn open_file_assistant(app: &SharedApp) {
    app.borrow_mut().file_assistant_open = true;
    dom::set_hidden("fa-verify-box", true);
    dom::set_hidden("fa-download-started-tip", true);
    dom::set_hidden("file-assistant-overlay", false);
    sync_file_assistant_layout(app);
    update_file_assistant_live_progress(app);
}

fn close_file_assistant(app: &SharedApp) {
    let mut st = app.borrow_mut();
    st.file_assistant_open = false;
    if let Some((old_u, _, _, _, _)) = st.pending_local_choice.take() {
        let _ = Url::revoke_object_url(&old_u);
    }
    dom::set_hidden("file-assistant-overlay", true);
}

fn sync_file_assistant_layout(app: &SharedApp) {
    let (media_opt, can_supply, host_upload, local_override, has_local) = {
        let st = app.borrow();
        (
            st.media.clone(),
            st.can_supply_media(),
            st.fa_host_mode_upload,
            st.using_local_override,
            st.local_object_url.is_some(),
        )
    };

    dom::set_hidden("fa-local-active-row", true);
    dom::set_hidden("btn-fa-back-to-stream", true);

    let Some(m) = media_opt else {
        // Host / Media Provider picking a file for an empty room
        dom::set_text("fa-title", "Escolher Filme para a Sala");
        dom::set_text(
            "fa-subtitle",
            "Arraste o vídeo para cá ou clique para procurar na sua pasta de filmes ou Downloads.",
        );
        dom::set_hidden("fa-expected-card", true);
        dom::set_hidden("fa-auto-download-section", true);
        dom::set_hidden("fa-save-pc-row", true);
        dom::set_hidden("fa-host-mode-section", !can_supply);
        dom::set_hidden("fa-local-select-section", !can_supply);

        if let Some(b1) = dom::el("btn-fa-host-upload") {
            let _ = b1.class_list().toggle_with_force("active", host_upload);
        }
        if let Some(b2) = dom::el("btn-fa-host-local") {
            let _ = b2.class_list().toggle_with_force("active", !host_upload);
        }
        dom::set_text(
            "fa-local-step-badge",
            if host_upload {
                "PASSO 2 · ENVIAR 1 VEZ PARA TODOS"
            } else {
                "PASSO 2 · APONTAR ARQUIVO LOCAL (0 BANDA)"
            },
        );
        dom::set_text(
            "fa-local-sec-title",
            if host_upload {
                "Envie o arquivo de vídeo"
            } else {
                "Selecione o arquivo que todos já têm"
            },
        );
        dom::set_text(
            "fa-local-sec-desc",
            if host_upload {
                "O arquivo sobe uma vez para o servidor; todo mundo assiste direto no navegador (Chrome, Firefox, celular ou TV) e pode baixar 100%."
            } else {
                "Não envia nada pela internet. Se alguém estiver no Firefox com arquivo .mkv, prefira a opção \"Enviar 1 vez para todos\"."
            },
        );
        dom::set_text(
            "fa-pick-btn-label",
            if host_upload {
                "📂 Escolher Vídeo para Enviar"
            } else {
                "📂 Escolher Vídeo Local (0 Banda)"
            },
        );
        return;
    };

    // Populate the high-contrast Expected File Identity Card
    dom::set_hidden("fa-expected-card", false);
    dom::set_text("fa-expected-name", &m.file_name);
    let mut meta_html = String::new();
    if m.file_size > 0 {
        meta_html.push_str(&format!(
            r#"<span class="badge badge-host">Tamanho: {}</span>"#,
            dom::format_bytes(m.file_size)
        ));
    }
    if !m.inspection.container.is_empty() {
        meta_html.push_str(&format!(
            r#"<span class="badge badge-muted">Formato: {}</span>"#,
            dom::escape_html(&m.inspection.container)
        ));
    }
    if let Some(dur) = m.duration_ms.filter(|d| *d > 0.0) {
        meta_html.push_str(&format!(
            r#"<span class="badge badge-muted">Duração: {}</span>"#,
            dom::format_time_ms(dur)
        ));
    }
    dom::set_html("fa-expected-meta", &meta_html);

    match m.mode {
        MediaSourceMode::LocalFileSync => {
            dom::set_text("fa-title", "Escolha o Arquivo do Filme");
            dom::set_text(
                "fa-subtitle",
                "Esta sala usa o modo Arquivo Local: selecione a sua cópia do vídeo para assistir sincronizado sem depender da internet.",
            );
            dom::set_text("fa-expected-kicker", "ARQUIVO QUE VOCÊ PRECISA PROCURAR NO SEU COMPUTADOR");
            dom::set_hidden("fa-auto-download-section", true);
            dom::set_hidden("fa-host-mode-section", true);
            dom::set_hidden("fa-save-pc-row", true);
            dom::set_hidden("fa-local-select-section", false);
            dom::set_text("fa-local-step-badge", "PASSO ÚNICO · SELECIONE OU ARRASTE O ARQUIVO");
            dom::set_text("fa-local-sec-title", "Encontre o vídeo acima na sua pasta");
            dom::set_text(
                "fa-local-sec-desc",
                "Clique no botão branco abaixo (a janela já filtra para mostrar só vídeos) ou arraste o arquivo da pasta Downloads para dentro do quadrado.",
            );
            dom::set_text("fa-pick-btn-label", "📂 Escolher Arquivo do Filme");

            if has_local {
                dom::set_hidden("fa-local-active-row", false);
                dom::set_text("fa-local-active-text", "✓ Arquivo local já carregado! Você pode trocar abaixo se precisar.");
            }

            // Immediate helpful Firefox diagnosis for LocalFileSync MKV/AVI/MOV-PCM!
            if hls_bridge::is_firefox() && is_firefox_local_incompatible(&m.file_name, &m.inspection) {
                dom::set_class("fa-verify-box", "fa-verify-box warn");
                dom::set_text("fa-verify-title", "⚠️ Atenção: você está usando o Firefox");
                dom::set_html(
                    "fa-verify-body",
                    &format!(
                        "O <strong>Firefox</strong> não consegue reproduzir <code>{}</code> direto do computador no modo <em>Arquivo Local (0 Banda)</em> (limitação nativa do Firefox para Matroska/MKV ou áudio QuickTime PCM).<br/><br/><strong>2 soluções fáceis:</strong><br/>1. Abra este mesmo link no <strong>Chrome, Edge ou Brave</strong>; <strong>ou</strong><br/>2. Peça ao Host para carregar o filme na aba <strong>Disco Local</strong> ou <strong>Enviar Arquivo (1x)</strong> — nesses modos o CineSync converte automaticamente via <strong>HLS Universal</strong> e o Firefox toca vídeo e áudio perfeitamente!",
                        dom::escape_html(&m.file_name)
                    ),
                );
                dom::set_hidden("btn-fa-confirm-watch", true);
                dom::set_hidden("btn-fa-repick", true);
                dom::set_hidden("btn-fa-use-anyway", true);
                dom::set_hidden("fa-verify-box", false);
            }
        }
        MediaSourceMode::HostStream
        | MediaSourceMode::HostFfmpegCompat
        | MediaSourceMode::RemoteProxy => {
            dom::set_text("fa-title", "Preparar Filme (Baixar 100%)");
            dom::set_text(
                "fa-subtitle",
                "Escolha a Opção 1 (automática) ou salve/selecione o arquivo no seu computador para assistir sem travar.",
            );
            dom::set_text("fa-expected-kicker", "FILME ATUAL NA SALA");
            dom::set_hidden("fa-auto-download-section", false);
            dom::set_hidden("fa-host-mode-section", true);
            dom::set_hidden("fa-local-select-section", false);
            dom::set_text("fa-local-step-badge", "OPÇÃO 2 · SALVAR NO PC (1X) OU JÁ TENHO O ARQUIVO");
            dom::set_text("fa-local-sec-title", "Baixar para a pasta Downloads ou abrir cópia do PC");
            dom::set_text(
                "fa-local-sec-desc",
                "Se você já baixou este filme antes (ou quiser salvar no computador), arraste ou selecione abaixo: o CineSync confere automaticamente se é o arquivo certo!",
            );
            dom::set_text("fa-pick-btn-label", "📂 2. Já baixei — Escolher Arquivo no PC");

            if let Some(ref su) = m.stream_url {
                if let Some(dl_a) = dom::el("btn-fa-download-pc") {
                    let sep = if su.contains('?') { "&" } else { "?" };
                    let _ = dl_a.set_attribute("href", &format!("{}{}download=1", su, sep));
                    let _ = dl_a.set_attribute("download", &m.file_name);
                }
                dom::set_hidden("fa-save-pc-row", false);
            } else {
                dom::set_hidden("fa-save-pc-row", true);
            }

            if local_override {
                dom::set_hidden("fa-local-active-row", false);
                dom::set_hidden("btn-fa-back-to-stream", false);
                dom::set_text(
                    "fa-local-active-text",
                    "✓ Usando sua cópia local do computador (100% pronto · 0 banda)",
                );
            }
        }
        _ => {
            close_file_assistant(app);
        }
    }
}

fn update_file_assistant_live_progress(app: &SharedApp) {
    let (is_streaming, local_override, pct, fully_cached) = {
        let st = app.borrow();
        let (p, fc) = st.download_progress_and_cached();
        (st.is_streaming_mode(), st.using_local_override, p, fc)
    };
    if !is_streaming {
        return;
    }

    let enabled = dom::input_el("chk-full-prefetch")
        .map(|c| c.checked())
        .unwrap_or(true);

    let (status_txt, bar_pct, done) = if local_override {
        ("✓ Usando sua cópia local do PC (100% pronto!)".into(), 100.0_f64, true)
    } else if prefetch::is_swapped() {
        ("✓ 100% baixado e ativo na memória do navegador!".into(), 100.0, true)
    } else if prefetch::is_completed() {
        ("✓ 100% baixado! Clique abaixo para ativar ou pause o vídeo.".into(), 100.0, true)
    } else if hls_bridge::hls_is_active() {
        (
            format!("Modo Universal HLS carregando automaticamente ({:.0}% em buffer)", pct),
            pct as f64,
            fully_cached,
        )
    } else if prefetch::is_skipped_too_large() {
        (
            if hls_bridge::is_low_memory() {
                format!("Celular/TV: streaming leve automático ({:.0}% em buffer). Use a Opção 2 se quiser salvar no aparelho.", pct)
            } else {
                format!("Arquivo maior que 3 GB: streaming progressivo ({:.0}%). Use a Opção 2 abaixo para baixar 1x no PC.", pct)
            },
            pct as f64,
            false,
        )
    } else if prefetch::total_bytes() > 0.0 {
        let dl = prefetch::downloaded_bytes() as u64;
        let tot = prefetch::total_bytes() as u64;
        let p = (dl as f64 / tot.max(1) as f64) * 100.0;
        let msg = if !enabled {
            format!("Download automático pausado ({} de {})", dom::format_bytes(dl), dom::format_bytes(tot))
        } else {
            format!("Baixando automaticamente: {} de {}", dom::format_bytes(dl), dom::format_bytes(tot))
        };
        (msg, p, false)
    } else {
        ("Iniciando pré-carregamento automático do vídeo...".into(), pct as f64, false)
    };

    dom::set_text("fa-dl-status-text", &status_txt);
    dom::set_text("fa-dl-pct-badge", &format!("{:.0}%", bar_pct.clamp(0.0, 100.0)));
    if let Some(bar) = dom::el("fa-dl-bar-fill") {
        let _ = bar.set_attribute("style", &format!("width:{:.1}%", bar_pct.clamp(0.0, 100.0)));
        let _ = bar.class_list().toggle_with_force("done", done);
    }

    dom::set_hidden(
        "btn-fa-enable-auto-dl",
        enabled || done || local_override || hls_bridge::hls_is_active() || prefetch::is_skipped_too_large(),
    );
    dom::set_hidden(
        "btn-fa-swap-now",
        !(prefetch::is_completed() && !prefetch::is_swapped() && !local_override),
    );
    dom::set_text(
        "btn-fa-continue-watching",
        if done {
            "▶ Voltar para o Filme"
        } else {
            "Assistir enquanto baixa em 2º plano"
        },
    );
}

fn activate_chosen_local_file(
    app: &SharedApp,
    obj_url: String,
    file_name: String,
    fingerprint: String,
    matched: bool,
) {
    let (is_streaming_room, cur_sec, was_playing, rate) = {
        let st = app.borrow();
        let (c, wp, r) = dom::video_el()
            .map(|v| {
                let t = v.current_time();
                (
                    if t.is_finite() { t } else { st.timeline.anchor_media_ms / 1000.0 },
                    !v.paused(),
                    v.playback_rate(),
                )
            })
            .unwrap_or((st.timeline.anchor_media_ms / 1000.0, false, st.timeline.playback_rate));
        (st.is_streaming_mode(), c, wp, r)
    };

    hls_bridge::hls_destroy();
    prefetch::reset();

    {
        let mut st = app.borrow_mut();
        if let Some(old) = st.local_object_url.take() {
            let _ = Url::revoke_object_url(&old);
        }
        st.local_object_url = Some(obj_url.clone());
        st.local_file_fingerprint = Some(fingerprint);
        st.local_file_matched = Some(matched);
        st.using_local_override = is_streaming_room;
        st.video_error_visible = false;
        if cur_sec > 0.05 {
            st.pending_blob_restore = Some((cur_sec, rate, was_playing));
        }
    }

    dom::set_hidden("stage-local-needed-overlay", true);
    dom::set_hidden("stage-error-overlay", true);

    if let Some(v) = dom::video_el() {
        v.set_src(&obj_url);
        v.load();
    }

    if matched {
        dom::set_html(
            "guest-local-match-status",
            &format!(
                r#"<span class="badge badge-ok">Arquivo Certo Verificado ✓</span> {}"#,
                dom::escape_html(&file_name)
            ),
        );
    } else {
        dom::set_html(
            "guest-local-match-status",
            &format!(
                r#"<span class="badge badge-warn">Versão diferente do Host</span> {} (confira se está na mesma cena)"#,
                dom::escape_html(&file_name)
            ),
        );
    }
    update_assistant_launcher_button(app);
}

fn handle_assistant_file_picked(app: SharedApp, file: File) {
    let raw_name = file.name();
    if let Some(hint) = non_video_file_hint(&raw_name) {
        dom::set_class("fa-verify-box", "fa-verify-box error");
        dom::set_text("fa-verify-title", "⚠️ Este arquivo não é um vídeo");
        dom::set_html(
            "fa-verify-body",
            &format!(
                "Você escolheu <code>{}</code>.<br/>{}",
                dom::escape_html(&raw_name),
                dom::escape_html(hint)
            ),
        );
        dom::set_hidden("btn-fa-confirm-watch", true);
        dom::set_hidden("btn-fa-repick", false);
        dom::set_hidden("btn-fa-use-anyway", true);
        dom::set_hidden("fa-verify-box", false);
        return;
    }

    let (media_opt, can_supply, host_upload) = {
        let st = app.borrow();
        (st.media.clone(), st.can_supply_media(), st.fa_host_mode_upload)
    };

    // Case A: Host or Delegated Media Provider choosing a file for an empty room
    if media_opt.is_none() && can_supply {
        if host_upload {
            upload_file_to_room_common(app, file, true);
        } else {
            let app_inner = app.clone();
            spawn_local(async move {
                match inspect_browser_file_in_wasm(&file).await {
                    Ok((file_name, file_size, fingerprint, _, inspection)) => {
                        if hls_bridge::is_firefox()
                            && is_firefox_local_incompatible(&file_name, &inspection)
                        {
                            dom::set_class("fa-verify-box", "fa-verify-box warn");
                            dom::set_text(
                                "fa-verify-title",
                                "⚠️ Este arquivo não toca no Firefox no modo Arquivo Local (0 Banda)",
                            );
                            dom::set_html(
                                "fa-verify-body",
                                &format!(
                                    "Você está no Firefox e escolheu <code>{}</code> ({}). Clique em <strong>Enviar 1 vez para todos</strong> acima para o CineSync converter automaticamente com HLS Universal (vídeo + áudio funcionando no Firefox e em qualquer navegador)!",
                                    dom::escape_html(&file_name),
                                    dom::escape_html(&inspection.container)
                                ),
                            );
                            dom::set_hidden("btn-fa-confirm-watch", true);
                            dom::set_hidden("btn-fa-repick", false);
                            dom::set_hidden("btn-fa-use-anyway", true);
                            dom::set_hidden("fa-verify-box", false);
                            return;
                        }
                        let obj_url = Url::create_object_url_with_blob(&file).ok();
                        {
                            let mut st = app_inner.borrow_mut();
                            if let Some(old) = st.local_object_url.take() {
                                let _ = Url::revoke_object_url(&old);
                            }
                            st.local_object_url = obj_url;
                            st.local_file_fingerprint = Some(fingerprint.clone());
                            st.local_file_matched = Some(true);
                            st.send_ws(&ClientMessage::SetLocalSyncMedia {
                                title: file_name.clone(),
                                file_name,
                                file_size,
                                fingerprint,
                                duration_ms: None,
                                inspection,
                            });
                        }
                        close_file_assistant(&app_inner);
                    }
                    Err(e) => dom::show_toast(&e, true),
                }
            });
        }
        return;
    }

    // Case B: Participant selecting/verifying their local copy of the room's movie
    let Some(expected) = media_opt else {
        return;
    };

    dom::set_class("fa-verify-box", "fa-verify-box");
    dom::set_text("fa-verify-title", "Verificando arquivo...");
    dom::set_text(
        "fa-verify-body",
        &format!(
            "Conferindo se {} ({}) é exatamente o mesmo filme da sala...",
            file.name(),
            dom::format_bytes(file.size() as u64)
        ),
    );
    dom::set_hidden("btn-fa-confirm-watch", true);
    dom::set_hidden("btn-fa-repick", true);
    dom::set_hidden("btn-fa-use-anyway", true);
    dom::set_hidden("fa-verify-box", false);

    let app_inner = app.clone();
    spawn_local(async move {
        match inspect_browser_file_in_wasm(&file).await {
            Ok((file_name, file_size, fp_full, fp_head, inspection)) => {
                // Guard Firefox against local MKV / AVI / PCM MOV that Gecko cannot play directly from disk
                if hls_bridge::is_firefox() && is_firefox_local_incompatible(&file_name, &inspection) {
                    let extra = if expected.mode != MediaSourceMode::LocalFileSync {
                        "Como esta sala já tem streaming do servidor, você não precisa usar arquivo local no Firefox — feche esta janela e assista pelo <strong>Modo Universal (HLS)</strong> que já está funcionando com áudio!"
                    } else {
                        "Abra este link no <strong>Chrome, Edge ou Brave</strong>, ou peça ao Host para carregar pela aba <strong>Disco Local</strong> ou <strong>Enviar Arquivo (1x)</strong> (que ativa HLS compatível com Firefox)."
                    };
                    dom::set_class("fa-verify-box", "fa-verify-box error");
                    dom::set_text(
                        "fa-verify-title",
                        "⚠️ O Firefox não consegue abrir este formato direto do computador",
                    );
                    dom::set_html(
                        "fa-verify-body",
                        &format!(
                            "Arquivo escolhido: <code>{}</code> ({}).<br/>{}",
                            dom::escape_html(&file_name),
                            dom::escape_html(&inspection.container),
                            extra
                        ),
                    );
                    dom::set_hidden("btn-fa-confirm-watch", true);
                    dom::set_hidden("btn-fa-repick", false);
                    dom::set_hidden("btn-fa-use-anyway", true);
                    dom::set_hidden("fa-verify-box", false);
                    return;
                }

                let exact_match = !expected.fingerprint.is_empty()
                    && (expected.fingerprint == fp_full || expected.fingerprint == fp_head);

                let Ok(obj_url) = Url::create_object_url_with_blob(&file) else {
                    dom::show_toast("Não foi possível abrir este arquivo no navegador.", true);
                    return;
                };

                if exact_match {
                    activate_chosen_local_file(&app_inner, obj_url, file_name.clone(), fp_full, true);
                    dom::set_class("fa-verify-box", "fa-verify-box ok");
                    dom::set_text("fa-verify-title", "✓ Arquivo certo confirmado!");
                    dom::set_html(
                        "fa-verify-body",
                        &format!(
                            "<strong>{}</strong> ({}) é <strong>100% idêntico</strong> ao filme da sala. Pronto para assistir sincronizado sem travar!",
                            dom::escape_html(&file_name),
                            dom::format_bytes(file_size)
                        ),
                    );
                    dom::set_hidden("btn-fa-confirm-watch", false);
                    dom::set_hidden("btn-fa-repick", true);
                    dom::set_hidden("btn-fa-use-anyway", true);
                    dom::set_hidden("fa-verify-box", false);
                    sync_file_assistant_layout(&app_inner);
                    // Keep the confirmation visible cleanly after layout sync!
                    dom::set_hidden("fa-verify-box", false);
                } else {
                    // Store pending choice so user sees a crystal-clear side-by-side comparison before deciding!
                    {
                        let mut st = app_inner.borrow_mut();
                        if let Some((old_u, _, _, _, _)) = st.pending_local_choice.take() {
                            let _ = Url::revoke_object_url(&old_u);
                        }
                        st.pending_local_choice =
                            Some((obj_url, file_name.clone(), file_size, fp_full, false));
                    }
                    dom::set_class("fa-verify-box", "fa-verify-box warn");
                    dom::set_text("fa-verify-title", "⚠️ Arquivo diferente do esperado pela sala");
                    dom::set_html(
                        "fa-verify-body",
                        &format!(
                            r#"Este arquivo tem tamanho ou conteúdo diferente do filme do Host. Se for outro episódio/filme, o vídeo vai ficar fora de sincronia.
                            <div class="fa-compare-grid">
                              <div class="fa-compare-col">
                                <span>ESPERADO PELA SALA</span>
                                <code>{}</code>
                                <small>{}</small>
                              </div>
                              <div class="fa-compare-col">
                                <span>ARQUIVO QUE VOCÊ ESCOLHEU</span>
                                <code>{}</code>
                                <small>{}</small>
                              </div>
                            </div>"#,
                            dom::escape_html(&expected.file_name),
                            dom::format_bytes(expected.file_size),
                            dom::escape_html(&file_name),
                            dom::format_bytes(file_size)
                        ),
                    );
                    dom::set_hidden("btn-fa-confirm-watch", true);
                    dom::set_hidden("btn-fa-repick", false);
                    dom::set_hidden("btn-fa-use-anyway", false);
                    dom::set_hidden("fa-verify-box", false);
                }
            }
            Err(e) => {
                dom::set_class("fa-verify-box", "fa-verify-box error");
                dom::set_text("fa-verify-title", "⚠️ Erro ao ler o arquivo");
                dom::set_text("fa-verify-body", &e);
                dom::set_hidden("btn-fa-confirm-watch", true);
                dom::set_hidden("btn-fa-repick", false);
                dom::set_hidden("btn-fa-use-anyway", true);
                dom::set_hidden("fa-verify-box", false);
            }
        }
    });
}

fn upload_file_to_room_common(app: SharedApp, file: File, from_assistant: bool) {
    let (room_id, auth_token) = {
        let st = app.borrow();
        (st.room_id.clone(), st.media_auth_token().unwrap_or_default())
    };
    if auth_token.is_empty() {
        dom::show_toast(
            "Apenas o Host ou o Fornecedor de Mídia autorizado pode enviar arquivos.",
            true,
        );
        return;
    }
    let progress_msg = format!(
        "Enviando {} ({})... aguarde concluir.",
        file.name(),
        dom::format_bytes(file.size() as u64)
    );
    dom::set_text("upload-status", &progress_msg);
    if from_assistant {
        dom::set_class("fa-verify-box", "fa-verify-box");
        dom::set_text("fa-verify-title", "Enviando filme para a sala...");
        dom::set_text("fa-verify-body", &progress_msg);
        dom::set_hidden("btn-fa-confirm-watch", true);
        dom::set_hidden("btn-fa-repick", true);
        dom::set_hidden("btn-fa-use-anyway", true);
        dom::set_hidden("fa-verify-box", false);
    }

    spawn_local(async move {
        let Ok(form) = FormData::new() else { return };
        let _ = form.append_with_blob_and_filename("file", &file, &file.name());
        let opts = RequestInit::new();
        opts.set_method("POST");
        opts.set_mode(RequestMode::Cors);
        opts.set_body(&form);
        let url = format!(
            "/api/rooms/{}/media/upload?host_token={}",
            room_id,
            js_sys::encode_uri_component(&auth_token)
        );
        let Ok(req) = Request::new_with_str_and_init(&url, &opts) else { return };
        match JsFuture::from(dom::window().fetch_with_request(&req)).await {
            Ok(resp_val) => {
                let resp: Response = resp_val.unchecked_into();
                if resp.ok() {
                    dom::set_text("upload-status", "Enviado com sucesso!");
                    if from_assistant {
                        close_file_assistant(&app);
                    }
                } else {
                    let err_txt = match resp.text() {
                        Ok(p) => JsFuture::from(p)
                            .await
                            .ok()
                            .and_then(|v| v.as_string())
                            .unwrap_or_default(),
                        Err(_) => String::new(),
                    };
                    let msg = if err_txt.trim().is_empty() {
                        format!("Erro HTTP {} ao enviar arquivo.", resp.status())
                    } else {
                        format!("Erro ao enviar: {}", err_txt.trim())
                    };
                    dom::set_text("upload-status", &msg);
                    if from_assistant {
                        dom::set_class("fa-verify-box", "fa-verify-box error");
                        dom::set_text("fa-verify-title", "⚠️ Falha ao enviar arquivo");
                        dom::set_text("fa-verify-body", &msg);
                        dom::set_hidden("btn-fa-repick", false);
                        dom::set_hidden("fa-verify-box", false);
                    }
                    dom::show_toast(&msg, true);
                }
            }
            Err(_) => {
                let msg = "Erro de rede no upload (verifique se o servidor ainda está aberto).";
                dom::set_text("upload-status", msg);
                if from_assistant {
                    dom::set_class("fa-verify-box", "fa-verify-box error");
                    dom::set_text("fa-verify-title", "⚠️ Erro de rede no envio");
                    dom::set_text("fa-verify-body", msg);
                    dom::set_hidden("btn-fa-repick", false);
                    dom::set_hidden("fa-verify-box", false);
                }
                dom::show_toast(msg, true);
            }
        }
    });
}

fn wire_drop_target(app: &SharedApp, elem_id: &'static str, open_modal_on_drop: bool) {
    let Some(target) = dom::el(elem_id) else {
        return;
    };

    let t_over = target.clone();
    let on_over = Closure::wrap(Box::new(move |e: DragEvent| {
        e.prevent_default();
        let _ = t_over.class_list().add_1("dragover");
    }) as Box<dyn FnMut(DragEvent)>);
    let _ = target.add_event_listener_with_callback("dragover", on_over.as_ref().unchecked_ref());
    on_over.forget();

    let t_leave = target.clone();
    let on_leave = Closure::wrap(Box::new(move |_e: DragEvent| {
        let _ = t_leave.class_list().remove_1("dragover");
    }) as Box<dyn FnMut(DragEvent)>);
    let _ = target.add_event_listener_with_callback("dragleave", on_leave.as_ref().unchecked_ref());
    on_leave.forget();

    let t_drop = target.clone();
    let app_drop = app.clone();
    let on_drop = Closure::wrap(Box::new(move |e: DragEvent| {
        e.prevent_default();
        let _ = t_drop.class_list().remove_1("dragover");
        let Some(dt) = e.data_transfer() else { return };
        let Some(files) = dt.files() else { return };
        let Some(file) = files.get(0) else { return };
        let allowed = {
            let st = app_drop.borrow();
            st.media.is_some() || st.can_supply_media()
        };
        if !allowed {
            return;
        }
        if open_modal_on_drop {
            open_file_assistant(&app_drop);
        }
        handle_assistant_file_picked(app_drop.clone(), file);
    }) as Box<dyn FnMut(DragEvent)>);
    let _ = target.add_event_listener_with_callback("drop", on_drop.as_ref().unchecked_ref());
    on_drop.forget();
}
