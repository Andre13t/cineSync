use crate::media_stream::parse_byte_range;
use crate::state::{generate_secret_token, AppState, RemoteProxySource};
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use futures_util::StreamExt;
use serde::Deserialize;
use std::time::Duration;
use sync_core::{
    compute_media_fingerprint, inspect_media_header, parse_remote_media_link, MediaDescriptor,
    MediaInspection, MediaSourceMode, PlaybackTimeline, RemoteMediaLink, ServerMessage,
};

#[derive(Debug, Deserialize)]
pub struct LoadLinkRequest {
    pub host_token: String,
    pub url: String,
}

#[derive(Debug, Deserialize)]
struct YouTubeOEmbed {
    title: Option<String>,
    author_name: Option<String>,
}

const USER_AGENT: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

/// Host loads a YouTube video, Google Drive movie link (publicly shared), or direct HTTP video URL.
pub async fn load_room_remote_link(
    State(state): State<AppState>,
    Path(room_id): Path<String>,
    Json(req): Json<LoadLinkRequest>,
) -> Result<Json<MediaDescriptor>, (StatusCode, String)> {
    let room = state
        .get_room(&room_id)
        .await
        .ok_or((StatusCode::NOT_FOUND, "Sala não encontrada.".into()))?;

    {
        let r = room.read().await;
        if !r.is_authorized_media_token(&req.host_token) {
            return Err((
                StatusCode::UNAUTHORIZED,
                "Apenas o Host ou o Fornecedor de Mídia autorizado pode carregar links.".into(),
            ));
        }
    }

    let parsed = parse_remote_media_link(&req.url).map_err(|e| (StatusCode::BAD_REQUEST, e))?;
    let room_key = room_id.trim().to_ascii_uppercase();

    match parsed {
        RemoteMediaLink::YouTube {
            video_id,
            start_secs,
        } => {
            let watch_url = format!("https://www.youtube.com/watch?v={}", video_id);
            let title = fetch_youtube_title(&video_id)
                .await
                .unwrap_or_else(|| format!("YouTube ({})", video_id));

            let descriptor = MediaDescriptor {
                title,
                file_name: format!("{}.youtube", video_id),
                file_size: 0,
                fingerprint: format!("yt-{}", video_id),
                mode: MediaSourceMode::YouTube,
                stream_url: None,
                compat_stream_url: None,
                hls_url: None,
                external_id: Some(video_id),
                source_url: Some(watch_url),
                duration_ms: None,
                inspection: MediaInspection {
                    container: "YouTube (IFrame API Oficial)".into(),
                    mime_type: "video/youtube".into(),
                    video_codecs: vec!["YouTube CDN Adaptativo".into()],
                    audio_codecs: vec!["YouTube Audio".into()],
                    subtitle_tracks: vec!["Legendas nativas do YouTube (CC)".into()],
                    chrome_native_likely: true,
                    firefox_native_likely: true,
                    needs_audio_transcode: false,
                    notes: vec![
                        "Cada navegador baixa direto do YouTube (0 banda de upload do Host). Sincronizado pelo relógio NTP + barreira de início.".into(),
                    ],
                },
                audio_tracks: Vec::new(),
                active_audio_track: 0,
                video_remux_safe: false,
                subtitles: Vec::new(),
                ffmpeg_available: state.ffmpeg_available,
            };

            let mut r = room.write().await;
            r.media_file_path = None;
            r.remote_media = None;
            r.subtitles.clear();
            r.media = Some(descriptor.clone());
            r.reset_all_user_ready();
            let now_ms = state.server_now_ms();
            r.timeline = PlaybackTimeline {
                seq: r.timeline.seq + 1,
                is_playing: false,
                anchor_media_ms: start_secs.unwrap_or(0) as f64 * 1000.0,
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

        RemoteMediaLink::GoogleDrive { file_id } => {
            let share_url = format!("https://drive.google.com/file/d/{}/view", file_id);
            let (proxy_src, file_name, head_bytes) = resolve_google_drive_stream(&file_id)
                .await
                .map_err(|e| (StatusCode::BAD_GATEWAY, e))?;

            let file_size = proxy_src.total_size.unwrap_or(0);
            let fingerprint = compute_media_fingerprint(file_size, &head_bytes, &[]);
            let mut inspection = inspect_media_header(&file_name, &head_bytes);
            inspection.notes.push(
                "Streaming via proxy HTTP Range (blocos de 2 MiB) a partir do Google Drive com pré-buffer de 15s e sincronia PLL.".into(),
            );

            let ver = generate_secret_token(6);
            let stream_url = format!("/api/rooms/{}/stream-remote?v={}", room_key, ver);
            let mut final_proxy = proxy_src;
            final_proxy.mime_type = inspection.mime_type.clone();

            let descriptor = MediaDescriptor {
                title: file_name.clone(),
                file_name,
                file_size,
                fingerprint,
                mode: MediaSourceMode::RemoteProxy,
                stream_url: Some(stream_url),
                compat_stream_url: None,
                hls_url: None,
                external_id: Some(file_id),
                source_url: Some(share_url),
                duration_ms: None,
                inspection,
                audio_tracks: Vec::new(),
                active_audio_track: 0,
                video_remux_safe: false,
                subtitles: Vec::new(),
                ffmpeg_available: state.ffmpeg_available,
            };

            let mut r = room.write().await;
            r.media_file_path = None;
            r.remote_media = Some(final_proxy);
            r.subtitles.clear();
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

        RemoteMediaLink::DirectUrl { url } => {
            let (proxy_src, file_name, head_bytes) = resolve_direct_url_stream(&url)
                .await
                .map_err(|e| (StatusCode::BAD_GATEWAY, e))?;

            let file_size = proxy_src.total_size.unwrap_or(0);
            let fingerprint = compute_media_fingerprint(file_size, &head_bytes, &[]);
            let mut inspection = inspect_media_header(&file_name, &head_bytes);
            inspection.notes.push(
                "URL direta via proxy HTTP Range (blocos de 2 MiB) com pré-buffer de 15s e sincronia PLL.".into(),
            );

            let ver = generate_secret_token(6);
            let stream_url = format!("/api/rooms/{}/stream-remote?v={}", room_key, ver);
            let mut final_proxy = proxy_src;
            final_proxy.mime_type = inspection.mime_type.clone();

            let descriptor = MediaDescriptor {
                title: file_name.clone(),
                file_name,
                file_size,
                fingerprint,
                mode: MediaSourceMode::RemoteProxy,
                stream_url: Some(stream_url),
                compat_stream_url: None,
                hls_url: None,
                external_id: None,
                source_url: Some(url),
                duration_ms: None,
                inspection,
                audio_tracks: Vec::new(),
                active_audio_track: 0,
                video_remux_safe: false,
                subtitles: Vec::new(),
                ffmpeg_available: state.ffmpeg_available,
            };

            let mut r = room.write().await;
            r.media_file_path = None;
            r.remote_media = Some(final_proxy);
            r.subtitles.clear();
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
    }
}

pub fn ensure_tls_provider() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        let _ = rustls::crypto::CryptoProvider::install_default(rustls_rustcrypto::provider());
    });
}

async fn fetch_youtube_title(video_id: &str) -> Option<String> {
    ensure_tls_provider();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .user_agent(USER_AGENT)
        .build()
        .ok()?;
    let url = format!(
        "https://www.youtube.com/oembed?url=https://www.youtube.com/watch?v={}&format=json",
        video_id
    );
    let resp = client.get(url).send().await.ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let data: YouTubeOEmbed = resp.json().await.ok()?;
    match (data.title, data.author_name) {
        (Some(t), Some(a)) if !t.is_empty() && !a.is_empty() => Some(format!("{} — {}", t, a)),
        (Some(t), _) if !t.is_empty() => Some(t),
        _ => None,
    }
}

fn build_remote_client() -> Result<reqwest::Client, String> {
    ensure_tls_provider();
    reqwest::Client::builder()
        .cookie_store(true)
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| format!("Falha ao criar cliente HTTP: {}", e))
}

async fn resolve_google_drive_stream(
    file_id: &str,
) -> Result<(RemoteProxySource, String, Vec<u8>), String> {
    let client = build_remote_client()?;
    let mut download_url = format!(
        "https://drive.usercontent.google.com/download?id={}&export=download&confirm=t",
        file_id
    );

    let resp = client
        .get(&download_url)
        .header(reqwest::header::RANGE, "bytes=0-262143")
        .send()
        .await
        .map_err(|e| format!("Falha ao conectar no Google Drive: {}", e))?;

    let final_url = resp.url().to_string();
    if final_url.contains("accounts.google.com") {
        return Err("Este arquivo do Google Drive exige login. Abra o arquivo no Drive → Compartilhar → altere para 'Qualquer pessoa com o link' e tente novamente.".into());
    }

    let ctype = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();

    let resp = if ctype.contains("text/html") {
        let html = resp
            .text()
            .await
            .map_err(|e| format!("Erro lendo resposta do Google Drive: {}", e))?;
        let lower = html.to_ascii_lowercase();

        if lower.contains("too many users have viewed or downloaded")
            || lower.contains("quota exceeded")
            || lower.contains("muitos usuários visualizaram")
        {
            return Err("O Google Drive atingiu o limite temporário de downloads para este arquivo. Crie uma cópia no seu próprio Drive ou use o arquivo local.".into());
        }

        if let Some(confirmed_url) = extract_gdrive_confirm_url(&html, file_id) {
            download_url = confirmed_url;
            let resp2 = client
                .get(&download_url)
                .header(reqwest::header::RANGE, "bytes=0-262143")
                .send()
                .await
                .map_err(|e| format!("Falha ao confirmar download no Drive: {}", e))?;
            let ctype2 = resp2
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();
            if ctype2.contains("text/html") {
                return Err("O Google Drive retornou uma página HTML em vez do vídeo. Confirme se o arquivo é público ('Qualquer pessoa com o link') e não atingiu a cota de download.".into());
            }
            resp2
        } else {
            return Err("Não foi possível baixar este link do Google Drive (verifique se o arquivo está como 'Qualquer pessoa com o link' e se é um link de arquivo, não de pasta).".into());
        }
    } else {
        resp
    };

    if !resp.status().is_success() {
        return Err(format!(
            "Google Drive respondeu HTTP {} (verifique se o arquivo existe e está público).",
            resp.status().as_u16()
        ));
    }

    let file_name = extract_filename_from_headers(resp.headers())
        .unwrap_or_else(|| format!("gdrive_{}.mp4", &file_id[..file_id.len().min(8)]));
    let total_size = extract_total_size_from_headers(resp.headers());
    let head_bytes = read_probe_bytes(resp, 262_144).await?;

    let proxy = RemoteProxySource {
        download_url,
        total_size,
        mime_type: "video/mp4".into(),
        client,
    };
    Ok((proxy, file_name, head_bytes))
}

async fn resolve_direct_url_stream(
    url: &str,
) -> Result<(RemoteProxySource, String, Vec<u8>), String> {
    let client = build_remote_client()?;
    let resp = client
        .get(url)
        .header(reqwest::header::RANGE, "bytes=0-262143")
        .send()
        .await
        .map_err(|e| format!("Falha ao acessar URL do vídeo: {}", e))?;

    if !resp.status().is_success() {
        return Err(format!(
            "Servidor remoto retornou HTTP {}.",
            resp.status().as_u16()
        ));
    }

    let ctype = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ctype.contains("text/html") {
        return Err("A URL informada retornou uma página HTML, não um arquivo de vídeo direto (.mp4/.mkv/.webm).".into());
    }

    let file_name = extract_filename_from_headers(resp.headers()).unwrap_or_else(|| {
        url.split('?')
            .next()
            .unwrap_or(url)
            .rsplit('/')
            .next()
            .filter(|s| !s.is_empty())
            .unwrap_or("video_remoto.mp4")
            .to_string()
    });
    let total_size = extract_total_size_from_headers(resp.headers());
    let head_bytes = read_probe_bytes(resp, 262_144).await?;

    let proxy = RemoteProxySource {
        download_url: url.to_string(),
        total_size,
        mime_type: "video/mp4".into(),
        client,
    };
    Ok((proxy, file_name, head_bytes))
}

async fn read_probe_bytes(resp: reqwest::Response, max_bytes: usize) -> Result<Vec<u8>, String> {
    let mut stream = resp.bytes_stream();
    let mut out = Vec::with_capacity(max_bytes.min(65_536));
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| format!("Erro lendo cabeçalho remoto: {}", e))?;
        let remaining = max_bytes.saturating_sub(out.len());
        if remaining == 0 {
            break;
        }
        let take = bytes.len().min(remaining);
        out.extend_from_slice(&bytes[..take]);
        if out.len() >= max_bytes {
            break;
        }
    }
    Ok(out)
}

/// Extract hidden confirmation parameters (`confirm`, `uuid`) from Google Drive's official
/// large-file virus-scan confirmation form.
pub fn extract_gdrive_confirm_url(html: &str, file_id: &str) -> Option<String> {
    if !html.contains("download-form") && !html.contains("uuid") {
        return None;
    }
    let confirm = extract_html_input_value(html, "confirm").unwrap_or_else(|| "t".into());
    let uuid = extract_html_input_value(html, "uuid");
    let mut url = format!(
        "https://drive.usercontent.google.com/download?id={}&export=download&confirm={}",
        file_id, confirm
    );
    if let Some(u) = uuid {
        url.push_str("&uuid=");
        url.push_str(&u);
    }
    Some(url)
}

fn extract_html_input_value(html: &str, name: &str) -> Option<String> {
    let needle = format!("name=\"{}\"", name);
    let idx = html.find(&needle)?;
    let slice = &html[idx..html.len().min(idx + 300)];
    let val_marker = "value=\"";
    let v_idx = slice.find(val_marker)? + val_marker.len();
    let rest = &slice[v_idx..];
    let end = rest.find('"')?;
    let val = &rest[..end];
    if val.is_empty() {
        None
    } else {
        Some(val.to_string())
    }
}

fn extract_filename_from_headers(headers: &reqwest::header::HeaderMap) -> Option<String> {
    let disp = headers
        .get(reqwest::header::CONTENT_DISPOSITION)?
        .to_str()
        .ok()?;
    if let Some(idx) = disp.find("filename=\"") {
        let rest = &disp[idx + 10..];
        if let Some(end) = rest.find('"') {
            let name = rest[..end].trim();
            if !name.is_empty() {
                return Some(name.to_string());
            }
        }
    }
    if let Some(idx) = disp.find("filename=") {
        let rest = &disp[idx + 9..];
        let name = rest.split(';').next().unwrap_or("").trim().trim_matches('"');
        if !name.is_empty() {
            return Some(name.to_string());
        }
    }
    None
}

fn extract_total_size_from_headers(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    if let Some(cr) = headers
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
    {
        if let Some(total) = cr.rsplit('/').next() {
            if let Ok(n) = total.trim().parse::<u64>() {
                return Some(n);
            }
        }
    }
    headers
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
}

/// Stream a Google Drive or Direct URL video through the local Rust server with capped
/// 2 MiB HTTP `206 Partial Content` Range chunks so seeking works cleanly and WebSocket
/// sync control frames never suffer bufferbloat!
pub async fn stream_room_remote_media(
    State(state): State<AppState>,
    Path(room_id): Path<String>,
    axum::extract::Query(q): axum::extract::Query<crate::media_stream::StreamQuery>,
    req_headers: HeaderMap,
) -> Response {
    let Some(room) = state.get_room(&room_id).await else {
        return (StatusCode::NOT_FOUND, "Sala não encontrada").into_response();
    };

    let (source, download_name) = {
        let r = room.read().await;
        let fname = r
            .media
            .as_ref()
            .map(|m| m.file_name.clone())
            .unwrap_or_else(|| "filme.mp4".into());
        match r.remote_media.clone() {
            Some(s) => (s, fname),
            None => {
                return (StatusCode::NOT_FOUND, "Nenhuma mídia remota carregada").into_response()
            }
        }
    };

    let client_range = if q.download == Some(1) {
        None
    } else {
        req_headers.get(header::RANGE).and_then(|v| v.to_str().ok())
    };

    // Cap upstream Range to 4 MiB for streaming; allow full stream for explicit ?download=1
    let upstream_range = if q.download == Some(1) {
        None
    } else {
        match (client_range, source.total_size) {
            (Some(r), Some(total)) => parse_byte_range(r, total)
                .map(|(s, e)| format!("bytes={}-{}", s, e)),
            (Some(r), None) => Some(r.to_string()),
            (None, Some(total)) if total > 4 * 1024 * 1024 => {
                Some(format!("bytes=0-{}", (4 * 1024 * 1024 - 1).min(total - 1)))
            }
            (None, _) => None,
        }
    };

    let mut req_builder = source.client.get(&source.download_url);
    if let Some(ref rng) = upstream_range {
        req_builder = req_builder.header(reqwest::header::RANGE, rng);
    }

    let upstream = match req_builder.send().await {
        Ok(r) => r,
        Err(e) => {
            return (
                StatusCode::BAD_GATEWAY,
                format!("Erro no streaming remoto: {}", e),
            )
                .into_response();
        }
    };

    let status = StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::OK);
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_str(&source.mime_type)
            .unwrap_or_else(|_| HeaderValue::from_static("video/mp4")),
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

    if let Some(cr) = upstream.headers().get(reqwest::header::CONTENT_RANGE) {
        if let Ok(val) = HeaderValue::from_bytes(cr.as_bytes()) {
            headers.insert(header::CONTENT_RANGE, val);
        }
    }
    if let Some(cl) = upstream.headers().get(reqwest::header::CONTENT_LENGTH) {
        if let Ok(val) = HeaderValue::from_bytes(cl.as_bytes()) {
            headers.insert(header::CONTENT_LENGTH, val);
        }
    }

    let stream = upstream.bytes_stream();
    (status, headers, Body::from_stream(stream)).into_response()
}

#[cfg(test)]
mod tests {
    use super::extract_gdrive_confirm_url;

    #[test]
    fn extracts_gdrive_virus_scan_form_url() {
        let html = r#"<form id="download-form" action="https://drive.usercontent.google.com/download"><input type="hidden" name="id" value="1234567890ab"><input type="hidden" name="confirm" value="t"><input type="hidden" name="uuid" value="abcd-1234-ef56"></form>"#;
        let url = extract_gdrive_confirm_url(html, "1234567890ab").unwrap();
        assert_eq!(
            url,
            "https://drive.usercontent.google.com/download?id=1234567890ab&export=download&confirm=t&uuid=abcd-1234-ef56"
        );
    }
}
