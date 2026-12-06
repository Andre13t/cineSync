mod audio_lab;
mod dom;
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
    compute_media_fingerprint, inspect_media_header, nearest_pulse_offset, AcousticPulseReport,
    ChatMessage, ClientMessage, ClockSyncEngine, MediaDescriptor, MediaSourceMode,
    MediaSyncController, PeerRole, PeerTelemetry, PlaybackTimeline, ReactionTestState,
    RoomSettings, ServerMessage, StressTestReport, SyncAction, SyncPulseState, SyncStatus,
};
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen_futures::{spawn_local, JsFuture};
use web_sys::{
    Event, File, FormData, HtmlTrackElement, KeyboardEvent, MessageEvent, Request, RequestInit,
    RequestMode, Response, Url, UrlSearchParams, WebSocket,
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

    // Local file sync state
    local_file_matched: Option<bool>,
    local_object_url: Option<String>,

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

    // Pure player popout mode (`?view=player`)
    player_only: bool,
    last_mouse_move_client_ms: f64,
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
            last_mouse_move_client_ms: 0.0,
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
        if let Some(ref m) = self.media {
            if m.mode == MediaSourceMode::LocalFileSync && self.local_file_matched == Some(true) {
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
        (0.0, false)
    }

    /// Effective buffered duration ahead (ms), combining native `<video>.buffered` and
    /// continuous background full-file preloading so the sidebar shows the true time loaded
    /// even past the 15s minimum (e.g., `10m 24s`, `1h 12m`).
    fn buffered_ahead_ms(&self) -> f64 {
        let native = self.native_buffered_ahead_ms();
        if !self.is_streaming_mode() {
            if let Some(ref m) = self.media {
                if m.mode == MediaSourceMode::LocalFileSync && self.local_file_matched == Some(true) {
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
        if let Some(chk) = dom::input_el("chk-full-prefetch") {
            chk.set_checked(prefetch_on);
        }
        prefetch::set_enabled(prefetch_on);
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

    // Check if opened via an invite link (`/?room=CINE-XXXX`) or Pure Player tab (`/?room=CINE-XXXX&view=player`)
    if let Ok(search) = dom::window().location().search() {
        if let Ok(params) = UrlSearchParams::new_with_str(&search) {
            let is_player_view = params
                .get("view")
                .map(|v| v.eq_ignore_ascii_case("player"))
                .unwrap_or(false);

            if let Some(room_code) = params.get("room") {
                let code = room_code.trim().to_ascii_uppercase();
                if !code.is_empty() {
                    if is_player_view {
                        {
                            let mut st = app.borrow_mut();
                            st.player_only = true;
                            st.last_mouse_move_client_ms = dom::perf_now();
                        }
                        if let Some(body) = dom::document().body() {
                            let _ = body.class_list().add_1("player-only-mode");
                        }
                        dom::set_hidden("lobby-view", true);
                        dom::set_hidden("room-view", false);

                        let nick = params
                            .get("nick")
                            .filter(|s| !s.trim().is_empty())
                            .unwrap_or_else(|| "Player".into());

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
                            let clean_url = format!(
                                "/?room={}&view=player&nick={}",
                                code,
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
                                dom::set_html(
                                    "invite-preview",
                                    &format!(
                                        "🎟 Convite para <strong>{}</strong> (<code>{}</code>) — {} pessoa(s) na sala{}{}",
                                        dom::escape_html(&info.room_name),
                                        dom::escape_html(&info.room_id),
                                        info.peer_count,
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

    // onclose
    let app_close = app.clone();
    let onclose = Closure::wrap(Box::new(move || {
        let in_room = !app_close.borrow().room_id.is_empty();
        if in_room {
            dom::set_class("sync-status-pill", "sync-pill desynced");
            dom::set_text("sync-status-text", "Desconectado do servidor");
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

            // Switch Lobby -> Room UI
            dom::set_hidden("lobby-view", true);
            dom::set_hidden("room-view", false);
            dom::set_text("room-title-badge", &snapshot.room_name);
            dom::set_text("room-code-badge", &room_id);
            if is_host {
                dom::set_class("role-badge", "badge badge-host");
                dom::set_text("role-badge", "HOST");
            } else {
                dom::set_class("role-badge", "badge badge-guest");
                dom::set_text("role-badge", "CONVIDADO");
            }

            dom::set_hidden("host-media-panel", !is_host);
            dom::set_hidden("host-settings-card", !is_host);
            dom::set_hidden("btn-quick-calibration", !is_host);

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
            ui::render_peers(&peers_clone, &peer_id);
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
            let (is_calib, is_yt, is_streaming, peers_snap, min_buf_secs, can_force, personal_off) = {
                let mut st = app.borrow_mut();
                let new_barrier = timeline.waiting_barrier
                    && (!st.timeline.waiting_barrier || st.timeline.seq != timeline.seq);
                st.timeline = timeline.clone();
                st.controller.config.deadband_ms = st.settings.deadband_ms;
                if new_barrier {
                    st.barrier_entered_client_ms = t3_client_ms;
                    st.barrier_best_buffered_ms = 0.0;
                    st.barrier_last_growth_client_ms = t3_client_ms;
                }
                if st.is_calibration_mode() {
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
                )
            };

            // CRITICAL: Apply Pause / Barrier / Seek IMMEDIATELY inside WebSocket onmessage
            // instead of waiting for requestAnimationFrame (which browsers freeze on background tabs!).
            if !timeline.is_playing || timeline.waiting_barrier {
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
                st.media = media.clone();
                st.timeline = timeline;
                st.use_compat_stream = media
                    .as_ref()
                    .map(|m| m.mode == MediaSourceMode::HostFfmpegCompat)
                    .unwrap_or(false);
                st.calib_media_ms = 0.0;
                st.calib_playing = false;
                st.calib_last_beep_sec = -1;
                st.local_file_matched = None;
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
            ui::render_peers(&peers, &my_id);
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
    }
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
    dom::storage_set("cinesync_personal_offset", &format!("{:.0}", offset_ms));
}

fn apply_media_to_stage(app: &SharedApp, media: Option<&MediaDescriptor>) {
    let (use_compat, local_url, is_host, start_sec) = {
        let st = app.borrow();
        (
            st.use_compat_stream,
            st.local_object_url.clone(),
            st.role == PeerRole::Host,
            (st.timeline.anchor_media_ms / 1000.0).max(0.0),
        )
    };

    ui::render_media_info(media, use_compat);

    let Some(m) = media else {
        dom::set_hidden("stage-empty", false);
        dom::set_hidden("calibration-canvas", true);
        dom::set_hidden("youtube-player-wrap", true);
        dom::set_hidden("guest-local-picker", true);
        yt::unload();
        prefetch::reset();
        if let Some(v) = dom::video_el() {
            let _ = v.pause();
            v.set_src("");
        }
        return;
    };

    dom::set_hidden("stage-empty", true);

    match m.mode {
        MediaSourceMode::CalibrationPattern => {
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
            dom::set_hidden("calibration-canvas", true);
            dom::set_hidden("cinema-video", true);
            dom::set_hidden("youtube-player-wrap", false);
            dom::set_hidden("guest-local-picker", true);
            prefetch::reset();
            if let Some(v) = dom::video_el() {
                let _ = v.pause();
                v.set_src("");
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
            if let (Some(v), Some(url)) = (dom::video_el(), local_url) {
                v.set_src(&url);
                v.load();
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
            let src = if use_compat {
                m.compat_stream_url
                    .as_deref()
                    .or(m.stream_url.as_deref())
                    .unwrap_or("")
            } else {
                m.stream_url.as_deref().unwrap_or("")
            };

            if let Some(v) = dom::video_el() {
                // Attach tracks for subtitles
                while let Some(child) = v.first_child() {
                    let _ = v.remove_child(&child);
                }
                let mut sub_opts = String::from(r#"<option value="-1">Legenda: Off</option>"#);
                for (idx, sub) in m.subtitles.iter().enumerate() {
                    if let Ok(tr_el) = dom::document().create_element("track") {
                        if let Ok(track) = tr_el.dyn_into::<HtmlTrackElement>() {
                            track.set_kind("subtitles");
                            track.set_label(&sub.label);
                            track.set_src(&sub.url);
                            if idx == 0 {
                                track.set_default(true);
                            }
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
                    if !m.subtitles.is_empty() {
                        sel.set_value("0");
                    }
                }

                if !src.is_empty() {
                    v.set_src(src);
                    v.load();
                    if !use_compat && m.file_size > 0 {
                        prefetch::start(src, m.file_size as f64, &m.inspection.mime_type);
                    } else {
                        prefetch::reset();
                    }
                }
            }
        }
    }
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
        (
            in_room,
            server_now,
            est,
            st.clock.is_locked(),
            st.is_calibration_mode(),
            st.is_youtube_mode(),
            st.is_streaming_mode(),
            st.settings.min_buffer_secs,
            st.timeline.clone(),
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
    let mut banner_text: Option<String> = None;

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
                server_now,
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
                .target_media_ms(&timeline, server_now);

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
                let wait_ms = effective_start - server_now;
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
        let has_src = !video.src().is_empty();
        if has_src {
            let actual_ms = {
                let t = video.current_time();
                if t.is_finite() { t * 1000.0 } else { 0.0 }
            };
            let paused = video.paused();
            let ready_state = video.ready_state();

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
                        // (>=4s buffered and unchanged for 4s), OR (3) slow-link 20s fallback with playable data.
                        (ready_state >= 3 && buf_ms >= required_ms)
                            || (ready_state >= 3 && buf_ms >= 4_000.0 && stalled_growth_ms >= 4_000.0)
                            || (ready_state >= 2 && waited >= 20_000.0)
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

            let action = app.borrow_mut().controller.evaluate(
                &timeline,
                server_now,
                client_now,
                actual_ms,
                paused,
                ready_state,
                clock_locked,
            );

            match action {
                SyncAction::None => {}
                SyncAction::PauseAt {
                    target_media_ms,
                    should_seek,
                } => {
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
                    if !video.paused() {
                        let _ = video.pause();
                    }
                    if should_seek && ready_state >= 1 {
                        video.set_current_time((target_media_ms / 1000.0).max(0.0));
                    }
                    banner_text = Some(format!("Iniciando juntos em {:.0} ms...", wait_ms));
                }
                SyncAction::PlayWithRate { playback_rate, .. } => {
                    let _ = Reflect::set(&video, &JsValue::from_str("preservesPitch"), &JsValue::TRUE);
                    if (video.playback_rate() - playback_rate).abs() > 0.002 {
                        video.set_playback_rate(playback_rate);
                    }
                    if video.paused() && ready_state >= 2 {
                        let _ = video.play();
                    }
                }
                SyncAction::HardSeek {
                    seek_to_media_ms,
                    resume_playing,
                    ..
                } => {
                    if ready_state >= 1 {
                        app.borrow_mut().seek_requested_at_ms = Some(client_now);
                        video.set_current_time((seek_to_media_ms / 1000.0).max(0.0));
                        video.set_playback_rate(timeline.playback_rate);
                        if resume_playing && video.paused() {
                            let _ = video.play();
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

        // Yield background full-file preloader whenever the 15s barrier is filling
        // or live playback native buffer drops under 10s so playback & WS always win!
        let native_buf = app.borrow().native_buffered_ahead_ms();
        let should_yield = timeline.waiting_barrier
            || (is_streaming && native_buf < 10_000.0 && !prefetch::is_completed());
        prefetch::set_yield(should_yield);

        // Zero-blink automatic swap to 100% local Blob cache once downloaded while paused
        if is_streaming && prefetch::is_completed() && !prefetch::is_swapped() {
            if let Some(v) = dom::video_el() {
                if v.paused() {
                    try_swap_video_to_cached_blob();
                }
            }
        }

        // Update background preloader status row in the sidebar buffer card
        if is_streaming {
            if prefetch::is_swapped() {
                dom::set_hidden("prefetch-status-row", false);
                dom::set_hidden("btn-swap-local-cache", true);
                dom::set_text("prefetch-status-text", "✓ 100% em buffer local");
            } else if prefetch::is_completed() {
                dom::set_hidden("prefetch-status-row", false);
                dom::set_hidden("btn-swap-local-cache", false);
                dom::set_text("prefetch-status-text", "✓ Download 100% pronto (troca ao pausar)");
            } else if prefetch::is_skipped_too_large() {
                dom::set_hidden("prefetch-status-row", false);
                dom::set_hidden("btn-swap-local-cache", true);
                dom::set_text(
                    "prefetch-status-text",
                    "Arquivo > 2 GB (buffer progressivo nativo)",
                );
            } else if prefetch::total_bytes() > 0.0 {
                let dl = prefetch::downloaded_bytes() as u64;
                let tot = prefetch::total_bytes() as u64;
                let pct = (dl as f64 / tot.max(1) as f64) * 100.0;
                dom::set_hidden("prefetch-status-row", false);
                dom::set_hidden("btn-swap-local-cache", true);
                let state_tag = if should_yield {
                    "aguardando play"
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
                dom::set_hidden("prefetch-status-row", true);
            }
        } else {
            dom::set_hidden("prefetch-status-row", true);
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
) -> Result<(String, u64, String, sync_core::MediaInspection), String> {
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

    let tail_start = ((file_size as f64) - 65_536.0).max(0.0);
    let tail_blob = file
        .slice_with_f64_and_f64(tail_start, file_size as f64)
        .map_err(|_| "Erro ao ler final do arquivo")?;
    let tail_ab = JsFuture::from(tail_blob.array_buffer())
        .await
        .map_err(|_| "Erro ao ler bytes finais")?;
    let tail = js_sys::Uint8Array::new(&tail_ab).to_vec();

    let fingerprint = compute_media_fingerprint(file_size, &head, &tail);
    let inspection = inspect_media_header(&file_name, &head);
    Ok((file_name, file_size, fingerprint, inspection))
}

fn wire_all_events(app: SharedApp) {
    // 1. Create Room (Host)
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
            let app_inner = app_c.clone();
            spawn_local(async move {
                #[derive(Serialize)]
                struct CreateReq {
                    room_name: String,
                    password: Option<String>,
                }
                match dom::post_json::<CreateReq, CreateRoomResp>(
                    "/api/rooms",
                    &CreateReq {
                        room_name,
                        password: password.clone(),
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
                            if nick.is_empty() { "Host".into() } else { nick },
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
            {
                let mut st = app_c.borrow_mut();
                if let Some(ws) = st.ws.take() {
                    let _ = ws.close();
                }
                st.audio_lab.disable_microphone();
                st.room_id.clear();
            }
            if let Some(v) = dom::video_el() {
                let _ = v.pause();
                v.set_src("");
            }
            yt::unload();
            prefetch::reset();
            dom::set_hidden("youtube-player-wrap", true);
            dom::set_hidden("room-view", true);
            dom::set_hidden("lobby-view", false);
        }) as Box<dyn FnMut()>);
        let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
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
            let (is_calib, is_yt, target_ms) = {
                let st = app_c.borrow();
                let now_s = st.clock.client_to_server_ms(dom::perf_now());
                (
                    st.is_calibration_mode(),
                    st.is_youtube_mode(),
                    st.controller.target_media_ms(&st.timeline, now_s),
                )
            };
            if is_calib {
                app_c.borrow_mut().calib_media_ms = target_ms;
            } else if is_yt {
                yt::seek_to((target_ms / 1000.0).max(0.0));
            } else if let Some(v) = dom::video_el() {
                v.set_current_time((target_ms / 1000.0).max(0.0));
            }
            dom::show_toast("Realinhamento instantâneo aplicado!", false);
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

    if let Some(sel) = dom::el("subtitle-select") {
        let cb = Closure::wrap(Box::new(move || {
            let chosen = dom::select_el("subtitle-select")
                .and_then(|s| s.value().parse::<i32>().ok())
                .unwrap_or(-1);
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
        }) as Box<dyn FnMut()>);
        let _ = sel.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref());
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

    // Video element seeked & waiting events (measures seek latency EMA + reports buffer stall)
    if let Some(video) = dom::video_el() {
        let app_s = app.clone();
        let on_seeked = Closure::wrap(Box::new(move || {
            let now = dom::perf_now();
            let mut st = app_s.borrow_mut();
            if let Some(req_at) = st.seek_requested_at_ms.take() {
                st.controller.record_seek_duration(now - req_at);
            }
        }) as Box<dyn FnMut()>);
        let _ = video.add_event_listener_with_callback("seeked", on_seeked.as_ref().unchecked_ref());
        on_seeked.forget();

        let app_w = app.clone();
        let on_waiting = Closure::wrap(Box::new(move || {
            // If 100% local cache is already downloaded, swap immediately instead of stalling!
            if prefetch::is_completed() && !prefetch::is_swapped() {
                try_swap_video_to_cached_blob();
                return;
            }
            let st = app_w.borrow();
            if st.timeline.is_playing && !st.timeline.waiting_barrier {
                let pos = st.current_media_ms();
                st.send_ws(&ClientMessage::PeerBuffering { media_ms: pos });
            }
        }) as Box<dyn FnMut()>);
        let _ = video.add_event_listener_with_callback("waiting", on_waiting.as_ref().unchecked_ref());
        on_waiting.forget();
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
            let (room_id, host_token) = {
                let st = app_c.borrow();
                (st.room_id.clone(), st.host_token.clone().unwrap_or_default())
            };
            dom::set_text("upload-status", &format!("Enviando {}...", file.name()));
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
                    js_sys::encode_uri_component(&host_token)
                );
                let Ok(req) = Request::new_with_str_and_init(&url, &opts) else { return };
                match JsFuture::from(dom::window().fetch_with_request(&req)).await {
                    Ok(resp_val) => {
                        let resp: Response = resp_val.unchecked_into();
                        if resp.ok() {
                            dom::set_text("upload-status", "Enviado com sucesso!");
                        } else {
                            dom::set_text("upload-status", "Erro ao enviar arquivo.");
                            dom::show_toast("Falha no upload.", true);
                        }
                    }
                    Err(_) => dom::set_text("upload-status", "Erro de rede no upload."),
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
            let app_inner = app_c.clone();
            spawn_local(async move {
                match inspect_browser_file_in_wasm(&file).await {
                    Ok((file_name, file_size, fingerprint, inspection)) => {
                        let obj_url = Url::create_object_url_with_blob(&file).ok();
                        {
                            let mut st = app_inner.borrow_mut();
                            if let Some(old) = st.local_object_url.take() {
                                let _ = Url::revoke_object_url(&old);
                            }
                            st.local_object_url = obj_url;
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

    // Local-file sync (Guest picks matching local file & verifies WASM hash)
    if let Some(inp) = dom::el("guest-local-file-input") {
        let app_c = app.clone();
        let cb = Closure::wrap(Box::new(move || {
            let Some(i) = dom::input_el("guest-local-file-input") else { return };
            let Some(file) = i.files().and_then(|l| l.get(0)) else { return };
            let app_inner = app_c.clone();
            spawn_local(async move {
                match inspect_browser_file_in_wasm(&file).await {
                    Ok((file_name, _, fingerprint, _)) => {
                        let expected_fp = app_inner
                            .borrow()
                            .media
                            .as_ref()
                            .map(|m| m.fingerprint.clone())
                            .unwrap_or_default();
                        let matched = !expected_fp.is_empty() && expected_fp == fingerprint;
                        let obj_url = Url::create_object_url_with_blob(&file).ok();
                        {
                            let mut st = app_inner.borrow_mut();
                            if let Some(old) = st.local_object_url.take() {
                                let _ = Url::revoke_object_url(&old);
                            }
                            st.local_object_url = obj_url.clone();
                            st.local_file_matched = Some(matched);
                        }
                        if let (Some(v), Some(u)) = (dom::video_el(), obj_url) {
                            v.set_src(&u);
                            v.load();
                        }
                        if matched {
                            dom::set_html(
                                "guest-local-match-status",
                                &format!(
                                    r#"<span class="badge badge-ok">Arquivo Idêntico Verificado ✓</span> {}"#,
                                    dom::escape_html(&file_name)
                                ),
                            );
                        } else {
                            dom::set_html(
                                "guest-local-match-status",
                                r#"<span class="badge badge-warn">Hash diferente do Host</span> (pode ainda tocar, mas verifique se é a mesma versão/corte)"#,
                            );
                        }
                    }
                    Err(e) => dom::show_toast(&e, true),
                }
            });
        }) as Box<dyn FnMut()>);
        let _ = inp.add_event_listener_with_callback("change", cb.as_ref().unchecked_ref());
        cb.forget();
    }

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
                st.controller.personal_offset_ms = snapped;
                (l, snapped)
            };
            dom::set_text(
                "webaudio-latency-label",
                &format!("Latência WebAudio detectada: {:.1} ms", lat.0),
            );
            apply_personal_offset_ui(lat.1);
            dom::show_toast(
                &format!("Compensação WebAudio ({:+.0}ms) aplicada!", lat.1),
                false,
            );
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
        let cb = Closure::wrap(Box::new(move || {
            try_swap_video_to_cached_blob();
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

    // 10. Global Spacebar handler (Reaction Test priority -> else synchronized Play/Pause)
    let app_key = app.clone();
    let on_key = Closure::wrap(Box::new(move |e: KeyboardEvent| {
        if e.code() != "Space" {
            return;
        }
        if let Some(active) = dom::document().active_element() {
            let tag = active.tag_name();
            if tag == "INPUT" || tag == "TEXTAREA" || tag == "SELECT" {
                return;
            }
        }
        let in_room = !app_key.borrow().room_id.is_empty();
        if !in_room {
            return;
        }
        let react_active = app_key
            .borrow()
            .reaction_test
            .as_ref()
            .map(|t| t.active)
            .unwrap_or(false);
        e.prevent_default();
        if react_active {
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
    if player_only {
        if let Some(root) = doc.document_element() {
            let _ = root.request_fullscreen();
            return;
        }
    }
    if let Some(stage) = dom::el("stage-box") {
        let _ = stage.request_fullscreen();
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
    let (room_id, host_token) = {
        let st = app.borrow();
        (st.room_id.clone(), st.host_token.clone().unwrap_or_default())
    };
    if host_token.is_empty() {
        dom::show_toast("Somente o Host pode carregar links na sala.", true);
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
                host_token,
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

fn try_swap_video_to_cached_blob() {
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
    v.set_src(&url);
    v.load();
    if cur.is_finite() && cur > 0.0 {
        v.set_current_time(cur);
    }
    v.set_playback_rate(rate);
    if was_playing {
        let _ = v.play();
    }
    dom::show_toast(
        "Filme 100% em buffer local. Seek instantâneo sem depender da rede.",
        false,
    );
}
