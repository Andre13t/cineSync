pub mod hls;
pub mod media_stream;
pub mod network;
pub mod remote_media;
pub mod state;
pub mod tunnel;
pub mod ws;

pub mod embedded_dist {
    include!(concat!(env!("OUT_DIR"), "/embedded_dist.rs"));
}

use axum::extract::{ConnectInfo, DefaultBodyLimit, Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use state::AppState;
use std::net::SocketAddr;
use std::path::PathBuf;
use sync_core::RoomMode;
use tower_http::cors::{Any, CorsLayer};
use tower_http::services::{ServeDir, ServeFile};

#[derive(Debug, Serialize, Deserialize)]
pub struct ServerInfoResponse {
    pub local_url: String,
    pub lan_urls: Vec<String>,
    pub public_url: Option<String>,
    pub default_media_dir: String,
    pub ffmpeg_available: bool,
    pub is_local_request: bool,
    pub tunnel_status: tunnel::TunnelStatus,
}

#[derive(Debug, Deserialize, Default)]
pub struct StartTunnelRequest {
    pub provider: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CreateRoomRequest {
    pub room_name: Option<String>,
    pub password: Option<String>,
    #[serde(default)]
    pub mode: RoomMode,
    pub streamer_live_url: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct CreateRoomResponse {
    pub room_id: String,
    pub host_token: String,
    pub room_name: String,
    #[serde(default)]
    pub mode: RoomMode,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RoomInfoResponse {
    pub room_id: String,
    pub room_name: String,
    pub peer_count: usize,
    pub has_password: bool,
    pub media_title: Option<String>,
    #[serde(default)]
    pub room_mode: RoomMode,
}

async fn get_server_info(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    State(state): State<AppState>,
) -> Json<ServerInfoResponse> {
    let lan_urls = state
        .lan_ips
        .iter()
        .map(|ip| format!("http://{}:{}", ip, state.port))
        .collect();
    let tunnel_status = state.tunnel.status().await;
    let public_url = tunnel_status
        .public_url
        .clone()
        .or_else(|| state.public_url.clone());
    Json(ServerInfoResponse {
        local_url: format!("http://127.0.0.1:{}", state.port),
        lan_urls,
        public_url,
        default_media_dir: state.default_media_dir.to_string_lossy().to_string(),
        ffmpeg_available: state.ffmpeg_available,
        is_local_request: media_stream::is_true_local_request(addr, &headers),
        tunnel_status,
    })
}

async fn get_tunnel_status(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    State(state): State<AppState>,
) -> Result<Json<tunnel::TunnelStatus>, (StatusCode, String)> {
    if !media_stream::is_true_local_request(addr, &headers) {
        return Err((
            StatusCode::FORBIDDEN,
            "Controle de túnel público só é permitido no computador do Host (localhost).".into(),
        ));
    }
    Ok(Json(state.tunnel.status().await))
}

async fn start_tunnel(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    State(state): State<AppState>,
    req: Option<Json<StartTunnelRequest>>,
) -> Result<Json<tunnel::TunnelStatus>, (StatusCode, String)> {
    if !media_stream::is_true_local_request(addr, &headers) {
        return Err((
            StatusCode::FORBIDDEN,
            "Abrir túnel público só é permitido a partir do computador do Host (localhost).".into(),
        ));
    }
    let provider = req.and_then(|j| j.0.provider);
    let status = state
        .tunnel
        .start(state.port, provider.as_deref())
        .await
        .map_err(|e| (StatusCode::BAD_GATEWAY, e))?;
    Ok(Json(status))
}

async fn stop_tunnel(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    State(state): State<AppState>,
) -> Result<Json<tunnel::TunnelStatus>, (StatusCode, String)> {
    if !media_stream::is_true_local_request(addr, &headers) {
        return Err((
            StatusCode::FORBIDDEN,
            "Parar túnel público só é permitido no Host (localhost).".into(),
        ));
    }
    state.tunnel.stop().await;
    Ok(Json(state.tunnel.status().await))
}

async fn create_room(
    State(state): State<AppState>,
    Json(req): Json<CreateRoomRequest>,
) -> Json<CreateRoomResponse> {
    let (room_id, host_token, room_name) = state
        .create_room(
            req.room_name.unwrap_or_default(),
            req.password,
            req.mode,
            req.streamer_live_url,
        )
        .await;
    Json(CreateRoomResponse {
        room_id,
        host_token,
        room_name,
        mode: req.mode,
    })
}

async fn list_rooms(State(state): State<AppState>) -> Json<Vec<RoomInfoResponse>> {
    let rooms_map = state.rooms.read().await;
    let room_arcs: Vec<_> = rooms_map.values().cloned().collect();
    drop(rooms_map);

    let mut out = Vec::new();
    for arc in room_arcs {
        let r = arc.read().await;
        out.push(RoomInfoResponse {
            room_id: r.id.clone(),
            room_name: r.name.clone(),
            peer_count: r.peers.len(),
            has_password: r.password.is_some(),
            media_title: r.media.as_ref().map(|m| m.title.clone()),
            room_mode: r.mode,
        });
    }
    Json(out)
}

async fn get_room_info(
    State(state): State<AppState>,
    Path(room_id): Path<String>,
) -> Result<Json<RoomInfoResponse>, (StatusCode, String)> {
    let room = state
        .get_room(&room_id)
        .await
        .ok_or((StatusCode::NOT_FOUND, "Sala não encontrada.".into()))?;
    let r = room.read().await;
    Ok(Json(RoomInfoResponse {
        room_id: r.id.clone(),
        room_name: r.name.clone(),
        peer_count: r.peers.len(),
        has_password: r.password.is_some(),
        media_title: r.media.as_ref().map(|m| m.title.clone()),
        room_mode: r.mode,
    }))
}

async fn serve_embedded_asset(uri: Uri) -> Response {
    let raw = uri.path().trim_start_matches('/');
    let key = if raw.is_empty() { "index.html" } else { raw };

    let (resolved_key, mime, bytes) = match embedded_dist::get_embedded_asset(key) {
        Some((m, b)) => (key, m, b),
        None => match embedded_dist::get_embedded_asset("index.html") {
            Some((m, b)) => ("index.html", m, b),
            None => {
                return (
                    StatusCode::NOT_FOUND,
                    "Frontend WebAssembly nao embutido e pasta dist/ nao encontrada.",
                )
                    .into_response();
            }
        },
    };

    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    let cache = if resolved_key == "index.html" {
        "no-cache"
    } else {
        "public, max-age=31536000, immutable"
    };
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    (StatusCode::OK, headers, bytes).into_response()
}

/// Build the full Axum router (API + WebSocket + HTTP Range Media Streaming + Static/Embedded WASM UI).
pub fn build_router(state: AppState, dist_dir: Option<PathBuf>) -> Router {
    let api = Router::new()
        .route("/api/server-info", get(get_server_info))
        .route("/api/tunnel/status", get(get_tunnel_status))
        .route("/api/tunnel/start", post(start_tunnel))
        .route("/api/tunnel/stop", post(stop_tunnel))
        .route("/api/rooms", get(list_rooms).post(create_room))
        .route("/api/rooms/{room_id}", get(get_room_info))
        .route("/api/fs/browse", get(media_stream::browse_local_fs))
        .route(
            "/api/rooms/{room_id}/media/local-path",
            post(media_stream::load_room_local_path),
        )
        .route(
            "/api/rooms/{room_id}/media/link",
            post(remote_media::load_room_remote_link),
        )
        .route(
            "/api/rooms/{room_id}/stream-remote",
            get(remote_media::stream_room_remote_media),
        )
        .route(
            "/api/rooms/{room_id}/media/upload",
            post(media_stream::upload_room_media)
                .layer(DefaultBodyLimit::max(8 * 1024 * 1024 * 1024)), // Up to 8GB upload
        )
        .route(
            "/api/rooms/{room_id}/subtitles/local-path",
            post(media_stream::attach_local_subtitle),
        )
        .route(
            "/api/rooms/{room_id}/subtitles/{sub_file}",
            get(media_stream::serve_subtitle_vtt),
        )
        .route(
            "/api/rooms/{room_id}/stream",
            get(media_stream::stream_room_media),
        )
        .route(
            "/api/rooms/{room_id}/stream-compat",
            get(media_stream::stream_room_media_compat),
        )
        .route(
            "/api/rooms/{room_id}/hls/{audio_seg}/{file_name}",
            get(hls::serve_room_hls),
        )
        .route("/ws", get(ws::ws_handler));

    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods(Any)
        .allow_headers(Any)
        .expose_headers(Any);

    let router = api.layer(cors).with_state(state);

    if let Some(dir) = dist_dir {
        let index_file = dir.join("index.html");
        router.fallback_service(ServeDir::new(dir).fallback(ServeFile::new(index_file)))
    } else if embedded_dist::HAS_EMBEDDED_DIST {
        router.fallback(get(serve_embedded_asset))
    } else {
        router
    }
}
