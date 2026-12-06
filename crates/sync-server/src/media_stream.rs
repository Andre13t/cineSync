use crate::state::{generate_secret_token, AppState, SubtitleEntry};
use axum::body::Body;
use axum::extract::{ConnectInfo, Multipart, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use std::io::SeekFrom;
use std::net::SocketAddr;
use std::path::{Path as StdPath, PathBuf};
use sync_core::{
    compute_media_fingerprint, inspect_media_header, is_supported_media_extension, srt_to_webvtt,
    MediaDescriptor, MediaSourceMode, PlaybackTimeline, ServerMessage, SubtitleTrackInfo,
};
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio_util::io::ReaderStream;

#[derive(Debug, Deserialize)]
pub struct BrowseQuery {
    pub path: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct FsEntry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    pub size: u64,
    pub is_media: bool,
    pub is_subtitle: bool,
}

#[derive(Debug, Serialize)]
pub struct BrowseResponse {
    pub current_path: String,
    pub parent_path: Option<String>,
    pub entries: Vec<FsEntry>,
}

/// Host-only (strict loopback IP check) local disk browser so the host can pick multi-GB
/// `.mkv`/`.mp4` files instantaneously with zero upload/copy.
pub async fn browse_local_fs(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    State(state): State<AppState>,
    Query(query): Query<BrowseQuery>,
) -> Result<Json<BrowseResponse>, (StatusCode, String)> {
    if !addr.ip().is_loopback() {
        return Err((
            StatusCode::FORBIDDEN,
            "A navegação em disco só é permitida no computador do Host (localhost).".into(),
        ));
    }

    let dir = match query.path {
        Some(p) if !p.trim().is_empty() => PathBuf::from(p.trim()),
        _ => state.default_media_dir.clone(),
    };

    if !dir.is_dir() {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("Pasta não encontrada: {}", dir.display()),
        ));
    }

    let mut read_dir = tokio::fs::read_dir(&dir)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    let mut entries = Vec::new();
    while let Ok(Some(entry)) = read_dir.next_entry().await {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let meta = match entry.metadata().await {
            Ok(m) => m,
            Err(_) => continue,
        };
        let is_dir = meta.is_dir();
        let lower = name.to_ascii_lowercase();
        let is_subtitle = lower.ends_with(".srt") || lower.ends_with(".vtt");
        let is_media = !is_dir && is_supported_media_extension(&name);

        if is_dir || is_media || is_subtitle {
            entries.push(FsEntry {
                name,
                path: path.to_string_lossy().to_string(),
                is_dir,
                size: if is_dir { 0 } else { meta.len() },
                is_media,
                is_subtitle,
            });
        }
    }

    entries.sort_by(|a, b| {
        b.is_dir
            .cmp(&a.is_dir)
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });

    let parent_path = dir.parent().map(|p| p.to_string_lossy().to_string());
    Ok(Json(BrowseResponse {
        current_path: dir.to_string_lossy().to_string(),
        parent_path,
        entries,
    }))
}

#[derive(Debug, Deserialize)]
pub struct LoadLocalPathRequest {
    pub host_token: String,
    pub file_path: String,
    pub use_ffmpeg_compat: Option<bool>,
}

/// Inspect a local file on disk (head 256KB + tail 64KB) in pure Rust.
pub async fn inspect_local_file(
    path: &StdPath,
) -> Result<(String, u64, String, sync_core::MediaInspection), String> {
    let mut file = File::open(path)
        .await
        .map_err(|e| format!("Falha ao abrir arquivo: {}", e))?;
    let meta = file
        .metadata()
        .await
        .map_err(|e| format!("Falha ao ler metadados: {}", e))?;
    if !meta.is_file() {
        return Err("O caminho informado não é um arquivo.".into());
    }
    let file_size = meta.len();
    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "midia".into());

    let head_len = (file_size as usize).min(262_144);
    let mut head = vec![0u8; head_len];
    if head_len > 0 {
        file.read_exact(&mut head)
            .await
            .map_err(|e| format!("Falha ao ler cabeçalho: {}", e))?;
    }

    let tail_len = (file_size as usize).min(65_536);
    let mut tail = vec![0u8; tail_len];
    if tail_len > 0 {
        file.seek(SeekFrom::Start(file_size.saturating_sub(tail_len as u64)))
            .await
            .map_err(|e| format!("Falha ao ler final do arquivo: {}", e))?;
        file.read_exact(&mut tail)
            .await
            .map_err(|e| format!("Falha ao ler bytes finais: {}", e))?;
    }

    let fingerprint = compute_media_fingerprint(file_size, &head, &tail);
    let inspection = inspect_media_header(&file_name, &head);
    Ok((file_name, file_size, fingerprint, inspection))
}

/// Auto-discover sibling `.srt` / `.vtt` subtitle files matching the video stem.
async fn discover_sibling_subtitles(
    video_path: &StdPath,
    room_id: &str,
) -> Vec<SubtitleEntry> {
    let mut subs = Vec::new();
    let Some(parent) = video_path.parent() else {
        return subs;
    };
    let Some(stem) = video_path.file_stem().and_then(|s| s.to_str()) else {
        return subs;
    };
    let stem_lower = stem.to_ascii_lowercase();

    let Ok(mut rd) = tokio::fs::read_dir(parent).await else {
        return subs;
    };

    while let Ok(Some(entry)) = rd.next_entry().await {
        let p = entry.path();
        if !p.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let lower = name.to_ascii_lowercase();
        if !(lower.ends_with(".srt") || lower.ends_with(".vtt")) {
            continue;
        }
        if !lower.starts_with(&stem_lower) {
            continue;
        }
        if let Ok(raw) = tokio::fs::read(&p).await {
            let text = String::from_utf8_lossy(&raw).to_string();
            let vtt = if lower.ends_with(".srt") {
                srt_to_webvtt(&text)
            } else {
                text
            };
            let id = format!("sub_{}", generate_secret_token(6));
            let _ = room_id;
            subs.push(SubtitleEntry {
                id,
                label: name,
                vtt_content: vtt,
            });
        }
    }
    subs
}

/// Host attaches a local file directly from disk to the room.
pub async fn load_room_local_path(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    State(state): State<AppState>,
    Path(room_id): Path<String>,
    Json(req): Json<LoadLocalPathRequest>,
) -> Result<Json<MediaDescriptor>, (StatusCode, String)> {
    if !addr.ip().is_loopback() {
        return Err((
            StatusCode::FORBIDDEN,
            "Carregar caminho local de disco só é permitido a partir do Host (localhost).".into(),
        ));
    }

    let room = state
        .get_room(&room_id)
        .await
        .ok_or((StatusCode::NOT_FOUND, "Sala não encontrada.".into()))?;

    {
        let r = room.read().await;
        if r.host_token != req.host_token {
            return Err((StatusCode::UNAUTHORIZED, "Token de host inválido.".into()));
        }
    }

    let path = PathBuf::from(req.file_path.trim().trim_matches('"'));
    let (file_name, file_size, fingerprint, inspection) = inspect_local_file(&path)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    let sibling_subs = discover_sibling_subtitles(&path, &room_id).await;
    let use_compat = req.use_ffmpeg_compat.unwrap_or(false) && state.ffmpeg_available;
    let mode = if use_compat {
        MediaSourceMode::HostFfmpegCompat
    } else {
        MediaSourceMode::HostStream
    };

    let room_key = room_id.trim().to_ascii_uppercase();
    let stream_url = format!("/api/rooms/{}/stream?v={}", room_key, &fingerprint[..8]);
    let compat_url = if state.ffmpeg_available {
        Some(format!(
            "/api/rooms/{}/stream-compat?v={}",
            room_key,
            &fingerprint[..8]
        ))
    } else {
        None
    };

    let mut r = room.write().await;
    r.subtitles.clear();
    let mut sub_infos = Vec::new();
    for s in sibling_subs {
        sub_infos.push(SubtitleTrackInfo {
            id: s.id.clone(),
            label: s.label.clone(),
            url: format!("/api/rooms/{}/subtitles/{}.vtt", room_key, s.id),
        });
        r.subtitles.insert(s.id.clone(), s);
    }

    let descriptor = MediaDescriptor {
        title: file_name.clone(),
        file_name,
        file_size,
        fingerprint,
        mode,
        stream_url: Some(stream_url),
        compat_stream_url: compat_url,
        external_id: None,
        source_url: None,
        duration_ms: None,
        inspection,
        subtitles: sub_infos,
        ffmpeg_available: state.ffmpeg_available,
    };

    r.media_file_path = Some(path);
    r.remote_media = None;
    r.media = Some(descriptor.clone());
    r.timeline = PlaybackTimeline {
        seq: r.timeline.seq + 1,
        is_playing: false,
        anchor_media_ms: 0.0,
        anchor_server_ms: state.server_now_ms(),
        playback_rate: 1.0,
        waiting_barrier: false,
    };

    let tl = r.timeline.clone();
    r.broadcast(ServerMessage::MediaUpdated {
        media: Some(descriptor.clone()),
        timeline: tl,
    });

    Ok(Json(descriptor))
}

#[derive(Debug, Deserialize)]
pub struct TokenQuery {
    pub host_token: String,
}

/// Upload a media file (or `.srt`/`.vtt` subtitle) via multipart form from the Host UI.
pub async fn upload_room_media(
    State(state): State<AppState>,
    Path(room_id): Path<String>,
    Query(q): Query<TokenQuery>,
    mut multipart: Multipart,
) -> Result<Json<MediaDescriptor>, (StatusCode, String)> {
    let room = state
        .get_room(&room_id)
        .await
        .ok_or((StatusCode::NOT_FOUND, "Sala não encontrada.".into()))?;

    {
        let r = room.read().await;
        if r.host_token != q.host_token {
            return Err((StatusCode::UNAUTHORIZED, "Token de host inválido.".into()));
        }
    }

    let room_key = room_id.trim().to_ascii_uppercase();
    let room_upload_dir = state.upload_dir.join(&room_key);
    tokio::fs::create_dir_all(&room_upload_dir)
        .await
        .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

    while let Some(mut field) = multipart
        .next_field()
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?
    {
        let raw_name = field
            .file_name()
            .map(|s| s.to_string())
            .unwrap_or_else(|| "midia.mkv".into());
        let safe_name: String = raw_name
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || matches!(c, '.' | '-' | '_' | ' ') {
                    c
                } else {
                    '_'
                }
            })
            .collect();

        let lower = safe_name.to_ascii_lowercase();
        if lower.ends_with(".srt") || lower.ends_with(".vtt") {
            let data = field
                .bytes()
                .await
                .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
            let text = String::from_utf8_lossy(&data).to_string();
            let vtt = if lower.ends_with(".srt") {
                srt_to_webvtt(&text)
            } else {
                text
            };
            let sub_id = format!("sub_{}", generate_secret_token(6));
            let mut r = room.write().await;
            r.subtitles.insert(
                sub_id.clone(),
                SubtitleEntry {
                    id: sub_id.clone(),
                    label: safe_name.clone(),
                    vtt_content: vtt,
                },
            );
            let sub_info = SubtitleTrackInfo {
                id: sub_id.clone(),
                label: safe_name,
                url: format!("/api/rooms/{}/subtitles/{}.vtt", room_key, sub_id),
            };
            if let Some(ref mut m) = r.media {
                m.subtitles.push(sub_info);
                let desc = m.clone();
                let tl = r.timeline.clone();
                r.broadcast(ServerMessage::MediaUpdated {
                    media: Some(desc.clone()),
                    timeline: tl,
                });
                return Ok(Json(desc));
            } else {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "Carregue primeiro um vídeo antes de anexar legendas.".into(),
                ));
            }
        }

        let dest = room_upload_dir.join(&safe_name);
        let mut out = File::create(&dest)
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

        while let Some(chunk) = field
            .chunk()
            .await
            .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?
        {
            out.write_all(&chunk)
                .await
                .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        }
        out.flush()
            .await
            .map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;

        let (file_name, file_size, fingerprint, inspection) = inspect_local_file(&dest)
            .await
            .map_err(|e| (StatusCode::BAD_REQUEST, e))?;

        let stream_url = format!("/api/rooms/{}/stream?v={}", room_key, &fingerprint[..8]);
        let compat_url = if state.ffmpeg_available {
            Some(format!(
                "/api/rooms/{}/stream-compat?v={}",
                room_key,
                &fingerprint[..8]
            ))
        } else {
            None
        };

        let descriptor = MediaDescriptor {
            title: file_name.clone(),
            file_name,
            file_size,
            fingerprint,
            mode: MediaSourceMode::HostStream,
            stream_url: Some(stream_url),
            compat_stream_url: compat_url,
            external_id: None,
            source_url: None,
            duration_ms: None,
            inspection,
            subtitles: Vec::new(),
            ffmpeg_available: state.ffmpeg_available,
        };

        let mut r = room.write().await;
        r.media_file_path = Some(dest);
        r.remote_media = None;
        r.media = Some(descriptor.clone());
        r.timeline = PlaybackTimeline {
            seq: r.timeline.seq + 1,
            is_playing: false,
            anchor_media_ms: 0.0,
            anchor_server_ms: state.server_now_ms(),
            playback_rate: 1.0,
            waiting_barrier: false,
        };
        let tl = r.timeline.clone();
        r.broadcast(ServerMessage::MediaUpdated {
            media: Some(descriptor.clone()),
            timeline: tl,
        });
        return Ok(Json(descriptor));
    }

    Err((StatusCode::BAD_REQUEST, "Nenhum arquivo recebido.".into()))
}

#[derive(Debug, Deserialize)]
pub struct LocalSubtitleRequest {
    pub host_token: String,
    pub file_path: String,
}

/// Host attaches a local `.srt`/`.vtt` subtitle from disk.
pub async fn attach_local_subtitle(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    State(state): State<AppState>,
    Path(room_id): Path<String>,
    Json(req): Json<LocalSubtitleRequest>,
) -> Result<Json<SubtitleTrackInfo>, (StatusCode, String)> {
    if !addr.ip().is_loopback() {
        return Err((
            StatusCode::FORBIDDEN,
            "Carregar legenda local só é permitido no Host (localhost).".into(),
        ));
    }
    let room = state
        .get_room(&room_id)
        .await
        .ok_or((StatusCode::NOT_FOUND, "Sala não encontrada.".into()))?;

    let path = PathBuf::from(req.file_path.trim().trim_matches('"'));
    let raw = tokio::fs::read(&path)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, format!("Erro lendo legenda: {}", e)))?;
    let label = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "legenda.vtt".into());
    let text = String::from_utf8_lossy(&raw).to_string();
    let vtt = if label.to_ascii_lowercase().ends_with(".srt") {
        srt_to_webvtt(&text)
    } else {
        text
    };

    let room_key = room_id.trim().to_ascii_uppercase();
    let sub_id = format!("sub_{}", generate_secret_token(6));
    let info = SubtitleTrackInfo {
        id: sub_id.clone(),
        label: label.clone(),
        url: format!("/api/rooms/{}/subtitles/{}.vtt", room_key, sub_id),
    };

    let mut r = room.write().await;
    if r.host_token != req.host_token {
        return Err((StatusCode::UNAUTHORIZED, "Token de host inválido.".into()));
    }
    r.subtitles.insert(
        sub_id.clone(),
        SubtitleEntry {
            id: sub_id,
            label,
            vtt_content: vtt,
        },
    );
    if let Some(ref mut m) = r.media {
        m.subtitles.push(info.clone());
        let desc = m.clone();
        let tl = r.timeline.clone();
        r.broadcast(ServerMessage::MediaUpdated {
            media: Some(desc),
            timeline: tl,
        });
    }
    Ok(Json(info))
}

/// Serve a WebVTT subtitle track for the room.
pub async fn serve_subtitle_vtt(
    State(state): State<AppState>,
    Path((room_id, sub_file)): Path<(String, String)>,
) -> Response {
    let Some(room) = state.get_room(&room_id).await else {
        return (StatusCode::NOT_FOUND, "Sala não encontrada").into_response();
    };
    let sub_id = sub_file.trim_end_matches(".vtt");
    let r = room.read().await;
    let Some(entry) = r.subtitles.get(sub_id) else {
        return (StatusCode::NOT_FOUND, "Legenda não encontrada").into_response();
    };
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/vtt; charset=utf-8"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache"),
    );
    (StatusCode::OK, headers, entry.vtt_content.clone()).into_response()
}

/// Maximum bytes served per open-ended `Range: bytes=start-` request (2 MiB).
/// Capping open-ended responses prevents `<video>` from flooding the Host's uplink
/// or Cloudflare Tunnel with tens of megabytes of queued data (bufferbloat), keeping
/// WebSocket Pause/Play/ClockPing control messages sub-50ms responsive!
const OPEN_RANGE_CHUNK_BYTES: u64 = 2 * 1024 * 1024;
const MAX_EXPLICIT_RANGE_BYTES: u64 = 4 * 1024 * 1024;

/// Parse an HTTP `Range: bytes=start-end` header according to RFC 7233,
/// with smart chunk capping so video streaming never starves WebSocket sync control.
pub(crate) fn parse_byte_range(range_header: &str, file_size: u64) -> Option<(u64, u64)> {
    if file_size == 0 {
        return None;
    }
    let spec = range_header.strip_prefix("bytes=")?;
    let first = spec.split(',').next()?.trim();
    let (start_str, end_str) = first.split_once('-')?;

    if start_str.is_empty() {
        // Suffix byte range: bytes=-500
        let suffix: u64 = end_str.parse().ok()?;
        if suffix == 0 {
            return None;
        }
        let start = file_size.saturating_sub(suffix.min(MAX_EXPLICIT_RANGE_BYTES));
        return Some((start, file_size - 1));
    }

    let start: u64 = start_str.parse().ok()?;
    if start >= file_size {
        return None;
    }

    let end = if end_str.is_empty() {
        let capped_end = start.saturating_add(OPEN_RANGE_CHUNK_BYTES - 1);
        capped_end.min(file_size - 1)
    } else {
        let parsed: u64 = end_str.parse().ok()?;
        let capped_end = start.saturating_add(MAX_EXPLICIT_RANGE_BYTES - 1);
        parsed.min(capped_end).min(file_size - 1)
    };

    if end < start {
        return None;
    }
    Some((start, end))
}

/// Stream the room's active media file with full RFC 7233 HTTP Range (`206 Partial Content`)
/// support for instant seeking across huge `.mkv`/`.mp4`/`.mpk` files.
pub async fn stream_room_media(
    State(state): State<AppState>,
    Path(room_id): Path<String>,
    req_headers: HeaderMap,
) -> Response {
    let Some(room) = state.get_room(&room_id).await else {
        return (StatusCode::NOT_FOUND, "Sala não encontrada").into_response();
    };

    let (file_path, mime_type) = {
        let r = room.read().await;
        let Some(p) = r.media_file_path.clone() else {
            return (StatusCode::NOT_FOUND, "Nenhuma mídia carregada pelo host").into_response();
        };
        let mime = r
            .media
            .as_ref()
            .map(|m| m.inspection.mime_type.clone())
            .unwrap_or_else(|| "application/octet-stream".into());
        (p, mime)
    };

    let mut file = match File::open(&file_path).await {
        Ok(f) => f,
        Err(_) => return (StatusCode::NOT_FOUND, "Arquivo de mídia inacessível").into_response(),
    };

    let meta = match file.metadata().await {
        Ok(m) => m,
        Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, "Erro de metadados").into_response(),
    };
    let file_size = meta.len();

    let range_hdr = req_headers
        .get(header::RANGE)
        .and_then(|v| v.to_str().ok());

    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&mime_type)
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream")),
    );
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=3600"),
    );

    if let Some(range_str) = range_hdr {
        let Some((start, end)) = parse_byte_range(range_str, file_size) else {
            headers.insert(
                header::CONTENT_RANGE,
                HeaderValue::from_str(&format!("bytes */{}", file_size)).unwrap(),
            );
            return (StatusCode::RANGE_NOT_SATISFIABLE, headers).into_response();
        };

        let chunk_len = end - start + 1;
        if file.seek(SeekFrom::Start(start)).await.is_err() {
            return (StatusCode::INTERNAL_SERVER_ERROR, "Erro ao fazer seek").into_response();
        }
        let limited = file.take(chunk_len);
        let stream = ReaderStream::with_capacity(limited, 64 * 1024);

        headers.insert(
            header::CONTENT_RANGE,
            HeaderValue::from_str(&format!("bytes {}-{}/{}", start, end, file_size)).unwrap(),
        );
        headers.insert(
            header::CONTENT_LENGTH,
            HeaderValue::from_str(&chunk_len.to_string()).unwrap(),
        );

        return (StatusCode::PARTIAL_CONTENT, headers, Body::from_stream(stream)).into_response();
    }

    let stream = ReaderStream::with_capacity(file, 64 * 1024);
    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from_str(&file_size.to_string()).unwrap(),
    );
    (StatusCode::OK, headers, Body::from_stream(stream)).into_response()
}

#[derive(Debug, Deserialize)]
pub struct CompatStreamQuery {
    pub start: Option<f64>,
}

/// Optional live FFmpeg compatibility remux (copies video + transcodes audio to AAC fragmented MP4)
/// for `.mkv` files with AC-3/DTS audio or Firefox playback.
pub async fn stream_room_media_compat(
    State(state): State<AppState>,
    Path(room_id): Path<String>,
    Query(q): Query<CompatStreamQuery>,
) -> Response {
    if !state.ffmpeg_available {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "FFmpeg não encontrado no PATH do Host.",
        )
            .into_response();
    }

    let Some(room) = state.get_room(&room_id).await else {
        return (StatusCode::NOT_FOUND, "Sala não encontrada").into_response();
    };

    let file_path = {
        let r = room.read().await;
        match r.media_file_path.clone() {
            Some(p) => p,
            None => return (StatusCode::NOT_FOUND, "Nenhuma mídia carregada").into_response(),
        }
    };

    let mut cmd = tokio::process::Command::new("ffmpeg");
    cmd.arg("-hide_banner")
        .arg("-loglevel")
        .arg("error");
    if let Some(sec) = q.start {
        if sec > 0.0 && sec.is_finite() {
            cmd.arg("-ss").arg(format!("{:.3}", sec));
        }
    }
    cmd.arg("-i")
        .arg(&file_path)
        .arg("-c:v")
        .arg("copy")
        .arg("-c:a")
        .arg("aac")
        .arg("-ac")
        .arg("2")
        .arg("-b:a")
        .arg("192k")
        .arg("-movflags")
        .arg("frag_keyframe+empty_moov+default_base_moof")
        .arg("-f")
        .arg("mp4")
        .arg("pipe:1")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                format!("Falha ao iniciar FFmpeg: {}", e),
            )
                .into_response();
        }
    };

    let stdout = match child.stdout.take() {
        Some(s) => s,
        None => {
            return (StatusCode::INTERNAL_SERVER_ERROR, "Stdout do FFmpeg indisponível")
                .into_response();
        }
    };

    // Keep child alive while streaming by spawning wait on drop/finish
    tokio::spawn(async move {
        let _ = child.wait().await;
    });

    let stream = ReaderStream::with_capacity(stdout, 64 * 1024);
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("video/mp4"));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    (StatusCode::OK, headers, Body::from_stream(stream)).into_response()
}
