use crate::tunnel::TunnelManager;
use rand::distributions::Alphanumeric;
use rand::{thread_rng, Rng};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use sync_core::{
    AcousticPulseReport, ChatMessage, MediaDescriptor, PeerRole, PeerTelemetry, PlaybackTimeline,
    ReactionTestState, RoomSettings, RoomSnapshot, ServerMessage, StressTestReport, SyncPulseState,
    SyncStatus,
};
use tokio::sync::{mpsc, RwLock};

pub type ClientTx = mpsc::UnboundedSender<ServerMessage>;

#[derive(Debug, Clone)]
pub struct SubtitleEntry {
    pub id: String,
    pub label: String,
    pub vtt_content: String,
}

#[derive(Debug, Clone)]
pub struct RemoteProxySource {
    pub download_url: String,
    pub total_size: Option<u64>,
    pub mime_type: String,
    pub client: reqwest::Client,
}

#[derive(Debug)]
pub struct PeerEntry {
    pub telemetry: PeerTelemetry,
    pub tx: ClientTx,
}

#[derive(Debug)]
pub struct Room {
    pub id: String,
    pub name: String,
    pub host_token: String,
    pub password: Option<String>,
    pub media: Option<MediaDescriptor>,
    /// Actual file path on host disk when streaming from host.
    pub media_file_path: Option<PathBuf>,
    /// Active remote video proxy (Google Drive public file or direct HTTP media URL).
    pub remote_media: Option<RemoteProxySource>,
    pub subtitles: HashMap<String, SubtitleEntry>,
    pub timeline: PlaybackTimeline,
    pub settings: RoomSettings,
    pub peers: HashMap<String, PeerEntry>,
    pub pulse: Option<SyncPulseState>,
    pub reaction_test: Option<ReactionTestState>,
    pub acoustic_reports: Vec<AcousticPulseReport>,
    pub stress_report: Option<StressTestReport>,
    pub chat: Vec<ChatMessage>,
    pub next_chat_id: u64,
    pub next_test_id: u64,
}

impl Room {
    pub fn new(id: String, name: String, host_token: String, password: Option<String>) -> Self {
        Self {
            id,
            name,
            host_token,
            password,
            media: None,
            media_file_path: None,
            remote_media: None,
            subtitles: HashMap::new(),
            timeline: PlaybackTimeline::default(),
            settings: RoomSettings::default(),
            peers: HashMap::new(),
            pulse: None,
            reaction_test: None,
            acoustic_reports: Vec::new(),
            stress_report: None,
            chat: Vec::new(),
            next_chat_id: 1,
            next_test_id: 1,
        }
    }

    pub fn peer_list(&self) -> Vec<PeerTelemetry> {
        let mut list: Vec<PeerTelemetry> = self
            .peers
            .values()
            .map(|p| p.telemetry.clone())
            .collect();
        list.sort_by(|a, b| {
            let ra = if a.role == PeerRole::Host { 0 } else { 1 };
            let rb = if b.role == PeerRole::Host { 0 } else { 1 };
            ra.cmp(&rb).then_with(|| a.name.cmp(&b.name))
        });
        list
    }

    pub fn snapshot(&self, server_now_ms: f64) -> RoomSnapshot {
        RoomSnapshot {
            room_id: self.id.clone(),
            room_name: self.name.clone(),
            server_now_ms,
            media: self.media.clone(),
            timeline: self.timeline.clone(),
            settings: self.settings.clone(),
            peers: self.peer_list(),
            pulse: self.pulse.clone(),
            reaction_test: self.reaction_test.clone(),
            acoustic_reports: self.acoustic_reports.clone(),
            stress_report: self.stress_report.clone(),
            chat: self.chat.clone(),
        }
    }

    pub fn broadcast(&self, msg: ServerMessage) {
        for peer in self.peers.values() {
            let _ = peer.tx.send(msg.clone());
        }
    }

    pub fn max_peer_rtt(&self) -> f64 {
        self.peers
            .values()
            .map(|p| p.telemetry.rtt_ms)
            .fold(0.0_f64, f64::max)
    }

    pub fn all_peers_ready_for(&self, seq: u64) -> bool {
        !self.peers.is_empty() && self.peers.values().all(|p| p.telemetry.ready_seq >= seq)
    }
}

#[derive(Clone)]
pub struct AppState {
    pub epoch: Instant,
    pub rooms: Arc<RwLock<HashMap<String, Arc<RwLock<Room>>>>>,
    pub port: u16,
    pub lan_ips: Vec<String>,
    pub public_url: Option<String>,
    pub default_media_dir: PathBuf,
    pub upload_dir: PathBuf,
    pub ffmpeg_available: bool,
    pub tunnel: TunnelManager,
}

impl AppState {
    pub fn new(
        port: u16,
        lan_ips: Vec<String>,
        public_url: Option<String>,
        default_media_dir: PathBuf,
        ffmpeg_available: bool,
    ) -> Self {
        let upload_dir = std::env::temp_dir().join("cinesync_wasm_uploads");
        let _ = std::fs::create_dir_all(&upload_dir);
        let tunnel = TunnelManager::new(public_url.clone());
        Self {
            epoch: Instant::now(),
            rooms: Arc::new(RwLock::new(HashMap::new())),
            port,
            lan_ips,
            public_url,
            default_media_dir,
            upload_dir,
            ffmpeg_available,
            tunnel,
        }
    }

    /// Monotonic server clock in milliseconds (immune to NTP/OS wall-clock jumps).
    pub fn server_now_ms(&self) -> f64 {
        self.epoch.elapsed().as_secs_f64() * 1000.0
    }

    pub async fn create_room(
        &self,
        room_name: String,
        password: Option<String>,
    ) -> (String, String, String) {
        let room_id = generate_room_code();
        let host_token = generate_secret_token(28);
        let clean_name = if room_name.trim().is_empty() {
            format!("Sala {}", room_id)
        } else {
            room_name.trim().to_string()
        };
        let clean_pass = password.and_then(|p| {
            let t = p.trim().to_string();
            if t.is_empty() { None } else { Some(t) }
        });

        let room = Arc::new(RwLock::new(Room::new(
            room_id.clone(),
            clean_name.clone(),
            host_token.clone(),
            clean_pass,
        )));

        self.rooms.write().await.insert(room_id.clone(), room);
        (room_id, host_token, clean_name)
    }

    pub async fn get_room(&self, room_id: &str) -> Option<Arc<RwLock<Room>>> {
        let key = room_id.trim().to_ascii_uppercase();
        self.rooms.read().await.get(&key).cloned()
    }
}

pub fn generate_room_code() -> String {
    const CHARS: &[u8] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
    let mut rng = thread_rng();
    let suffix: String = (0..4)
        .map(|_| {
            let idx = rng.gen_range(0..CHARS.len());
            CHARS[idx] as char
        })
        .collect();
    format!("CINE-{}", suffix)
}

pub fn generate_secret_token(len: usize) -> String {
    thread_rng()
        .sample_iter(&Alphanumeric)
        .take(len)
        .map(char::from)
        .collect()
}

pub fn new_peer_telemetry(peer_id: String, name: String, role: PeerRole) -> PeerTelemetry {
    PeerTelemetry {
        peer_id,
        name,
        role,
        rtt_ms: 0.0,
        jitter_ms: 0.0,
        clock_uncertainty_ms: 999.0,
        drift_ms: 0.0,
        playback_rate: 1.0,
        personal_offset_ms: 0.0,
        audio_output_latency_ms: 0.0,
        buffered_ahead_ms: 0.0,
        download_progress_pct: 0.0,
        fully_cached: false,
        status: SyncStatus::Calibrating,
        local_file_matched: None,
        ready_seq: 0,
    }
}
