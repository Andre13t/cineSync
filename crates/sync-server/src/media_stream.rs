use crate::hls::{convert_ass_to_vtt, extract_embedded_subtitles, probe_media_file};
use crate::network::find_ffmpeg_binary;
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
    compute_media_fingerprint, inspect_media_slices, is_supported_media_extension,
    shift_webvtt_timestamps, srt_to_webvtt, MediaDescriptor, MediaSourceMode, PlaybackTimeline,
    ServerMessage, SubtitleTrackInfo,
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

/// True only when the request originates directly from the Host's own computer
/// (loopback IP AND NOT forwarded through a Cloudflare Tunnel / reverse proxy).
pub(crate) fn is_true_local_request(addr: SocketAddr, headers: &HeaderMap) -> bool {
    addr.ip().is_loopback()
        && !headers.contains_key("cf-connecting-ip")
        && !headers.contains_key("x-forwarded-for")
}

/// Host-only (strict loopback IP check) local disk browser so the host can pick multi-GB
/// `.mkv`/`.mp4` files instantaneously with zero upload/copy.
pub async fn browse_local_fs(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    State(state): State<AppState>,
    Query(query): Query<BrowseQuery>,
) -> Result<Json<BrowseResponse>, (StatusCode, String)> {
    if !is_true_local_request(addr, &headers) {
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
        let is_subtitle = lower.ends_with(".srt")
            || lower.ends_with(".vtt")
            || lower.ends_with(".ass")
            || lower.ends_with(".ssa");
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

    let tail_len = (file_size as usize).min(262_144);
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
    let mut inspection = inspect_media_slices(&file_name, &head, &tail);

    // Some MP4 recordings place a >256 KB `moov` atom up to ~2 MiB before EOF.
    if inspection.video_codecs.is_empty()
        && head.len() >= 12
        && &head[4..8] == b"ftyp"
        && file_size > 262_144
    {
        let deep_tail_len = (file_size as usize).min(2 * 1024 * 1024);
        let mut deep_tail = vec![0u8; deep_tail_len];
        if file
            .seek(SeekFrom::Start(file_size.saturating_sub(deep_tail_len as u64)))
            .await
            .is_ok()
            && file.read_exact(&mut deep_tail).await.is_ok()
        {
            inspection = inspect_media_slices(&file_name, &head, &deep_tail);
        }
    }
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
        if !(lower.ends_with(".srt")
            || lower.ends_with(".vtt")
            || lower.ends_with(".ass")
            || lower.ends_with(".ssa"))
        {
            continue;
        }
        if !lower.starts_with(&stem_lower) {
            continue;
        }
        let vtt_opt = if lower.ends_with(".ass") || lower.ends_with(".ssa") {
            convert_ass_to_vtt(&p).await
        } else if let Ok(raw) = tokio::fs::read(&p).await {
            let text = String::from_utf8_lossy(&raw).to_string();
            Some(if lower.ends_with(".srt") {
                srt_to_webvtt(&text)
            } else {
                text
            })
        } else {
            None
        };
        if let Some(vtt) = vtt_opt {
            let id = format!("sub_{}", generate_secret_token(6));
            let _ = room_id;
            subs.push(SubtitleEntry {
                id,
                label: name,
                vtt_content: vtt,
                language: None,
                embedded: false,
            });
        }
    }
    subs
}

/// Host attaches a local file directly from disk to the room.
pub async fn load_room_local_path(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    State(state): State<AppState>,
    Path(room_id): Path<String>,
    Json(req): Json<LoadLocalPathRequest>,
) -> Result<Json<MediaDescriptor>, (StatusCode, String)> {
    if !is_true_local_request(addr, &headers) {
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
    let (file_name, file_size, fingerprint, mut inspection) = inspect_local_file(&path)
        .await
        .map_err(|e| (StatusCode::BAD_REQUEST, e))?;

    let probed = probe_media_file(&path).await;
    let mut duration_ms = None;
    let mut audio_tracks = Vec::new();
    let mut active_audio_track = 0usize;
    let mut video_remux_safe = false;
    let mut all_subs = discover_sibling_subtitles(&path, &room_id).await;

    if let Some(p) = probed {
        duration_ms = p.duration_ms;
        if !p.video_codecs.is_empty() {
            inspection.video_codecs = p.video_codecs;
        }
        if !p.audio_codecs.is_empty() {
            inspection.audio_codecs = p.audio_codecs;
        }
        if p.needs_audio_transcode {
            inspection.needs_audio_transcode = true;
            inspection.firefox_native_likely = false;
        }
        video_remux_safe = p.video_remux_safe;
        active_audio_track = p.default_audio_index;
        audio_tracks = p.audio_tracks;
        if !p.embedded_subtitles.is_empty() {
            let embedded = extract_embedded_subtitles(&path, &p.embedded_subtitles).await;
            all_subs.extend(embedded);
        }
    }

    let use_compat = req.use_ffmpeg_compat.unwrap_or(false) && state.ffmpeg_available;
    let mode = if use_compat {
        MediaSourceMode::HostFfmpegCompat
    } else {
        MediaSourceMode::HostStream
    };

    let room_key = room_id.trim().to_ascii_uppercase();
    let fp8 = &fingerprint[..fingerprint.len().min(8)];
    let stream_url = format!("/api/rooms/{}/stream?v={}", room_key, fp8);
    let compat_url = if state.ffmpeg_available {
        Some(format!(
            "/api/rooms/{}/stream-compat?v={}&audio={}",
            room_key, fp8, active_audio_track
        ))
    } else {
        None
    };
    let hls_url = if state.ffmpeg_available {
        Some(format!(
            "/api/rooms/{}/hls/a{}/index.m3u8?v={}",
            room_key, active_audio_track, fp8
        ))
    } else {
        None
    };

    let hls_mgr = {
        let r = room.read().await;
        r.hls.clone()
    };
    hls_mgr.lock().await.reset().await;

    let mut r = room.write().await;
    r.subtitles.clear();
    r.subtitle_offset_ms = 0.0;
    let mut sub_infos = Vec::new();
    for s in all_subs {
        sub_infos.push(SubtitleTrackInfo {
            id: s.id.clone(),
            label: s.label.clone(),
            url: format!("/api/rooms/{}/subtitles/{}.vtt", room_key, s.id),
            language: s.language.clone(),
            embedded: s.embedded,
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
        hls_url,
        external_id: None,
        source_url: None,
        duration_ms,
        inspection,
        audio_tracks,
        active_audio_track,
        video_remux_safe,
        subtitles: sub_infos,
        ffmpeg_available: state.ffmpeg_available,
    };

    r.media_file_path = Some(path);
    r.remote_media = None;
    r.media = Some(descriptor.clone());
    r.reset_all_user_ready();
    let now_ms = state.server_now_ms();
    r.timeline = PlaybackTimeline {
        seq: r.timeline.seq + 1,
        is_playing: false,
        anchor_media_ms: 0.0,
        anchor_server_ms: now_ms,
        playback_rate: 1.0,
        waiting_barrier: false,
    };
    r.timeline_history.clear();
    r.record_timeline_event();

    let tl = r.timeline.clone();
    r.broadcast(ServerMessage::MediaUpdated {
        media: Some(descriptor.clone()),
        timeline: tl,
    });
    let peers = r.peer_list();
    r.broadcast(ServerMessage::PeersUpdated {
        peers,
        server_now_ms: now_ms,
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
        if !r.is_authorized_media_token(&q.host_token) {
            return Err((
                StatusCode::UNAUTHORIZED,
                "Apenas o Host ou o Fornecedor de Mídia autorizado pode enviar arquivos.".into(),
            ));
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
        if lower.ends_with(".srt")
            || lower.ends_with(".vtt")
            || lower.ends_with(".ass")
            || lower.ends_with(".ssa")
        {
            let data = field
                .bytes()
                .await
                .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()))?;
            let vtt = if lower.ends_with(".ass") || lower.ends_with(".ssa") {
                let tmp_sub = room_upload_dir.join(&safe_name);
                let _ = tokio::fs::write(&tmp_sub, &data).await;
                let conv = convert_ass_to_vtt(&tmp_sub).await;
                let _ = tokio::fs::remove_file(&tmp_sub).await;
                conv.ok_or((
                    StatusCode::BAD_REQUEST,
                    "FFmpeg necessário para converter legendas .ass/.ssa.".into(),
                ))?
            } else {
                let text = String::from_utf8_lossy(&data).to_string();
                if lower.ends_with(".srt") {
                    srt_to_webvtt(&text)
                } else {
                    text
                }
            };
            let sub_id = format!("sub_{}", generate_secret_token(6));
            let mut r = room.write().await;
            r.subtitles.insert(
                sub_id.clone(),
                SubtitleEntry {
                    id: sub_id.clone(),
                    label: safe_name.clone(),
                    vtt_content: vtt,
                    language: None,
                    embedded: false,
                },
            );
            let sub_info = SubtitleTrackInfo {
                id: sub_id.clone(),
                label: safe_name,
                url: format!("/api/rooms/{}/subtitles/{}.vtt", room_key, sub_id),
                language: None,
                embedded: false,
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

        let (file_name, file_size, fingerprint, mut inspection) = inspect_local_file(&dest)
            .await
            .map_err(|e| (StatusCode::BAD_REQUEST, e))?;

        let probed = probe_media_file(&dest).await;
        let mut duration_ms = None;
        let mut audio_tracks = Vec::new();
        let mut active_audio_track = 0usize;
        let mut video_remux_safe = false;
        let mut extracted_subs = Vec::new();

        if let Some(p) = probed {
            duration_ms = p.duration_ms;
            if !p.video_codecs.is_empty() {
                inspection.video_codecs = p.video_codecs;
            }
            if !p.audio_codecs.is_empty() {
                inspection.audio_codecs = p.audio_codecs;
            }
            video_remux_safe = p.video_remux_safe;
            active_audio_track = p.default_audio_index;
            audio_tracks = p.audio_tracks;
            if !p.embedded_subtitles.is_empty() {
                extracted_subs = extract_embedded_subtitles(&dest, &p.embedded_subtitles).await;
            }
        }

        let fp8 = &fingerprint[..fingerprint.len().min(8)];
        let stream_url = format!("/api/rooms/{}/stream?v={}", room_key, fp8);
        let compat_url = if state.ffmpeg_available {
            Some(format!(
                "/api/rooms/{}/stream-compat?v={}&audio={}",
                room_key, fp8, active_audio_track
            ))
        } else {
            None
        };
        let hls_url = if state.ffmpeg_available {
            Some(format!(
                "/api/rooms/{}/hls/a{}/index.m3u8?v={}",
                room_key, active_audio_track, fp8
            ))
        } else {
            None
        };

        let hls_mgr = {
            let r = room.read().await;
            r.hls.clone()
        };
        hls_mgr.lock().await.reset().await;

        let mut r = room.write().await;
        r.subtitles.clear();
        r.subtitle_offset_ms = 0.0;
        let mut sub_infos = Vec::new();
        for s in extracted_subs {
            sub_infos.push(SubtitleTrackInfo {
                id: s.id.clone(),
                label: s.label.clone(),
                url: format!("/api/rooms/{}/subtitles/{}.vtt", room_key, s.id),
                language: s.language.clone(),
                embedded: s.embedded,
            });
            r.subtitles.insert(s.id.clone(), s);
        }

        let descriptor = MediaDescriptor {
            title: file_name.clone(),
            file_name,
            file_size,
            fingerprint,
            mode: MediaSourceMode::HostStream,
            stream_url: Some(stream_url),
            compat_stream_url: compat_url,
            hls_url,
            external_id: None,
            source_url: None,
            duration_ms,
            inspection,
            audio_tracks,
            active_audio_track,
            video_remux_safe,
            subtitles: sub_infos,
            ffmpeg_available: state.ffmpeg_available,
        };

        r.media_file_path = Some(dest);
        r.remote_media = None;
        r.media = Some(descriptor.clone());
        r.reset_all_user_ready();
        let now_ms = state.server_now_ms();
        r.timeline = PlaybackTimeline {
            seq: r.timeline.seq + 1,
            is_playing: false,
            anchor_media_ms: 0.0,
            anchor_server_ms: now_ms,
            playback_rate: 1.0,
            waiting_barrier: false,
        };
        r.timeline_history.clear();
        r.record_timeline_event();
        let tl = r.timeline.clone();
        r.broadcast(ServerMessage::MediaUpdated {
            media: Some(descriptor.clone()),
            timeline: tl,
        });
        let peers = r.peer_list();
        r.broadcast(ServerMessage::PeersUpdated {
            peers,
            server_now_ms: now_ms,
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
    headers: HeaderMap,
    State(state): State<AppState>,
    Path(room_id): Path<String>,
    Json(req): Json<LocalSubtitleRequest>,
) -> Result<Json<SubtitleTrackInfo>, (StatusCode, String)> {
    if !is_true_local_request(addr, &headers) {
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
    let label = path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "legenda.vtt".into());
    let lower = label.to_ascii_lowercase();
    let vtt = if lower.ends_with(".ass") || lower.ends_with(".ssa") {
        convert_ass_to_vtt(&path).await.ok_or((
            StatusCode::BAD_REQUEST,
            "FFmpeg necessário para converter legendas .ass/.ssa.".into(),
        ))?
    } else {
        let raw = tokio::fs::read(&path)
            .await
            .map_err(|e| (StatusCode::BAD_REQUEST, format!("Erro lendo legenda: {}", e)))?;
        let text = String::from_utf8_lossy(&raw).to_string();
        if lower.ends_with(".srt") {
            srt_to_webvtt(&text)
        } else {
            text
        }
    };

    let room_key = room_id.trim().to_ascii_uppercase();
    let sub_id = format!("sub_{}", generate_secret_token(6));
    let info = SubtitleTrackInfo {
        id: sub_id.clone(),
        label: label.clone(),
        url: format!("/api/rooms/{}/subtitles/{}.vtt", room_key, sub_id),
        language: None,
        embedded: false,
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
            language: None,
            embedded: false,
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

#[derive(Debug, Deserialize, Default)]
pub struct SubtitleQuery {
    pub offset_ms: Option<f64>,
}

/// Serve a WebVTT subtitle track for the room, applying either explicit `?offset_ms=`
/// or the room's active Host-synchronized `subtitle_offset_ms`.
pub async fn serve_subtitle_vtt(
    State(state): State<AppState>,
    Path((room_id, sub_file)): Path<(String, String)>,
    Query(q): Query<SubtitleQuery>,
) -> Response {
    let Some(room) = state.get_room(&room_id).await else {
        return (StatusCode::NOT_FOUND, "Sala não encontrada").into_response();
    };
    let sub_id = sub_file.trim_end_matches(".vtt");
    let r = room.read().await;
    let Some(entry) = r.subtitles.get(sub_id) else {
        return (StatusCode::NOT_FOUND, "Legenda não encontrada").into_response();
    };
    let offset = q.offset_ms.unwrap_or(r.subtitle_offset_ms);
    let body = shift_webvtt_timestamps(&entry.vtt_content, offset);
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/vtt; charset=utf-8"),
    );
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-cache"),
    );
    (StatusCode::OK, headers, body).into_response()
}

/// Maximum bytes served per open-ended `Range: bytes=start-` request (4 MiB).
/// Capping open-ended responses prevents `<video>` from flooding the Host's uplink
/// or Cloudflare Tunnel with tens of megabytes of queued data (bufferbloat), while giving
/// high-bitrate `.mkv`/`.mp4` files plenty of initial data to decode & buffer cleanly.
const OPEN_RANGE_CHUNK_BYTES: u64 = 4 * 1024 * 1024;
const MAX_EXPLICIT_RANGE_BYTES: u64 = 8 * 1024 * 1024;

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

#[derive(Debug, Deserialize, Default)]
pub struct StreamQuery {
    pub download: Option<u8>,
}

/// Stream the room's active media file with full RFC 7233 HTTP Range (`206 Partial Content`)
/// support for instant seeking across huge `.mkv`/`.mp4`/`.mpk` files.
/// Pass `?download=1` to download the full file once (`Content-Disposition: attachment`).
pub async fn stream_room_media(
    State(state): State<AppState>,
    Path(room_id): Path<String>,
    Query(q): Query<StreamQuery>,
    req_headers: HeaderMap,
) -> Response {
    let Some(room) = state.get_room(&room_id).await else {
        return (StatusCode::NOT_FOUND, "Sala não encontrada").into_response();
    };

    let (file_path, mime_type, download_name) = {
        let r = room.read().await;
        let Some(p) = r.media_file_path.clone() else {
            return (StatusCode::NOT_FOUND, "Nenhuma mídia carregada pelo host").into_response();
        };
        let mime = r
            .media
            .as_ref()
            .map(|m| m.inspection.mime_type.clone())
            .unwrap_or_else(|| "application/octet-stream".into());
        let fname = r
            .media
            .as_ref()
            .map(|m| m.file_name.clone())
            .unwrap_or_else(|| "filme.mp4".into());
        (p, mime, fname)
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

    let range_hdr = if q.download == Some(1) {
        None
    } else {
        req_headers.get(header::RANGE).and_then(|v| v.to_str().ok())
    };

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
    if q.download == Some(1) {
        let safe_dl: String = download_name
            .chars()
            .filter(|c| c.is_ascii() && *c != '"' && *c != '\\' && *c != '\r' && *c != '\n')
            .collect();
        let cd = format!(
            "attachment; filename=\"{}\"",
            if safe_dl.is_empty() { "filme.mp4" } else { &safe_dl }
        );
        if let Ok(hv) = HeaderValue::from_str(&cd) {
            headers.insert(header::CONTENT_DISPOSITION, hv);
        }
    }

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
    pub audio: Option<usize>,
}

/// Optional live FFmpeg compatibility remux (copies video + transcodes chosen audio track to AAC fragmented MP4)
/// for `.mkv` files with AC-3/DTS audio or Firefox playback.
pub async fn stream_room_media_compat(
    State(state): State<AppState>,
    Path(room_id): Path<String>,
    Query(q): Query<CompatStreamQuery>,
) -> Response {
    let Some(ffmpeg_bin) = find_ffmpeg_binary() else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "FFmpeg não encontrado no computador do Host.",
        )
            .into_response();
    };

    let Some(room) = state.get_room(&room_id).await else {
        return (StatusCode::NOT_FOUND, "Sala não encontrada").into_response();
    };

    let (file_path, active_audio) = {
        let r = room.read().await;
        match r.media_file_path.clone() {
            Some(p) => {
                let a_idx = q
                    .audio
                    .unwrap_or_else(|| r.media.as_ref().map(|m| m.active_audio_track).unwrap_or(0));
                (p, a_idx)
            }
            None => return (StatusCode::NOT_FOUND, "Nenhuma mídia carregada").into_response(),
        }
    };

    let mut cmd = tokio::process::Command::new(ffmpeg_bin);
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
        .arg("-map")
        .arg("0:v:0")
        .arg("-map")
        .arg(format!("0:a:{}?", active_audio))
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
