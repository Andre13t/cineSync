use crate::network::{find_ffmpeg_binary, find_ffprobe_binary};
use crate::state::{generate_secret_token, AppState, SubtitleEntry};
use axum::body::Body;
use axum::extract::{Path, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path as StdPath, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use sync_core::AudioTrackInfo;
use tokio::fs::File;
use tokio::process::Child;
use tokio::sync::Mutex;
use tokio_util::io::ReaderStream;
use tracing::{info, warn};

#[derive(Debug, Clone)]
pub struct EmbeddedSubMeta {
    /// 0-based subtitle stream index (`0:s:<sub_index>` in FFmpeg).
    pub sub_index: usize,
    pub label: String,
    pub language: Option<String>,
    pub codec: String,
}

#[derive(Debug, Clone, Default)]
pub struct ProbedMedia {
    pub duration_ms: Option<f64>,
    pub video_codecs: Vec<String>,
    pub audio_codecs: Vec<String>,
    pub video_remux_safe: bool,
    pub needs_audio_transcode: bool,
    pub audio_tracks: Vec<AudioTrackInfo>,
    pub default_audio_index: usize,
    pub embedded_subtitles: Vec<EmbeddedSubMeta>,
}

#[derive(Debug, Deserialize)]
struct FfprobeOutput {
    #[serde(default)]
    streams: Vec<FfprobeStream>,
    format: Option<FfprobeFormat>,
}

#[derive(Debug, Deserialize)]
struct FfprobeFormat {
    duration: Option<String>,
}

#[derive(Debug, Deserialize)]
struct FfprobeStream {
    codec_type: Option<String>,
    codec_name: Option<String>,
    pix_fmt: Option<String>,
    channels: Option<u32>,
    #[serde(default)]
    disposition: HashMap<String, i32>,
    #[serde(default)]
    tags: HashMap<String, String>,
}

/// Inspect a local media file with `ffprobe` to discover exact duration, video remux safety,
/// all audio language/codec tracks, and embedded text subtitle tracks.
pub async fn probe_media_file(path: &StdPath) -> Option<ProbedMedia> {
    let ffprobe = find_ffprobe_binary()?;
    let output = tokio::process::Command::new(ffprobe)
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await
        .ok()?;

    if !output.status.success() {
        return None;
    }

    let parsed: FfprobeOutput = serde_json::from_slice(&output.stdout).ok()?;
    let mut probed = ProbedMedia::default();

    if let Some(fmt) = parsed.format {
        if let Some(dur_s) = fmt.duration.and_then(|s| s.parse::<f64>().ok()) {
            if dur_s.is_finite() && dur_s > 0.0 {
                probed.duration_ms = Some(dur_s * 1000.0);
            }
        }
    }

    let mut audio_idx = 0usize;
    let mut sub_idx = 0usize;
    let mut found_default_audio = false;

    for st in parsed.streams {
        let kind = st.codec_type.as_deref().unwrap_or("");
        let codec = st.codec_name.as_deref().unwrap_or("").to_ascii_lowercase();

        match kind {
            "video" => {
                // Skip attached cover-art thumbnails (mjpeg/png attached_pic)
                if st.disposition.get("attached_pic").copied().unwrap_or(0) == 1 {
                    continue;
                }
                let nice = pretty_video_codec(&codec);
                if !probed.video_codecs.contains(&nice) {
                    probed.video_codecs.push(nice);
                }
                if probed.video_codecs.len() == 1 {
                    let pix = st.pix_fmt.as_deref().unwrap_or("");
                    // H.264 8-bit 4:2:0 is universally hardware-decoded on Chrome, Firefox, Brave,
                    // Safari/iOS, Android, Linux, and Smart TVs via `-c:v copy`!
                    probed.video_remux_safe = codec == "h264"
                        && matches!(pix, "" | "yuv420p" | "yuvj420p" | "nv12");
                }
            }
            "audio" => {
                let lang = tag_ci(&st.tags, "language").filter(|l| l != "und" && !l.is_empty());
                let title = tag_ci(&st.tags, "title").filter(|t| !t.is_empty());
                let channels = st.channels.unwrap_or(2);
                let is_def = st.disposition.get("default").copied().unwrap_or(0) == 1;
                if is_def && !found_default_audio {
                    probed.default_audio_index = audio_idx;
                    found_default_audio = true;
                }

                let nice_codec = pretty_audio_codec(&codec);
                if !probed.audio_codecs.contains(&nice_codec) {
                    probed.audio_codecs.push(nice_codec.clone());
                }
                let browser_safe_audio = matches!(
                    codec.as_str(),
                    "aac" | "mp3" | "opus" | "vorbis" | "flac"
                );
                if !browser_safe_audio && !codec.is_empty() {
                    probed.needs_audio_transcode = true;
                }

                let ch_label = match channels {
                    1 => "1.0".to_string(),
                    2 => "2.0".to_string(),
                    6 => "5.1".to_string(),
                    8 => "7.1".to_string(),
                    n => format!("{}ch", n),
                };

                let lang_name = lang.as_deref().map(pretty_language);
                let base_name = match (lang_name, title) {
                    (Some(l), Some(t)) if !t.to_ascii_lowercase().contains(&l.to_ascii_lowercase()) => {
                        format!("{} — {}", l, t)
                    }
                    (_, Some(t)) => t,
                    (Some(l), None) => l,
                    (None, None) => format!("Áudio #{}", audio_idx + 1),
                };

                let label = format!("{} ({} {})", base_name, nice_codec, ch_label);
                probed.audio_tracks.push(AudioTrackInfo {
                    index: audio_idx,
                    label,
                    language: lang,
                    codec: nice_codec,
                    channels,
                    is_default: is_def,
                });
                audio_idx += 1;
            }
            "subtitle" => {
                // Only extract text-based subtitles convertible to WebVTT (skip PGS/VobSub bitmaps)
                let is_text_sub = matches!(
                    codec.as_str(),
                    "subrip" | "srt" | "ass" | "ssa" | "webvtt" | "mov_text" | "text" | "utf8"
                );
                if is_text_sub {
                    let lang = tag_ci(&st.tags, "language").filter(|l| l != "und" && !l.is_empty());
                    let title = tag_ci(&st.tags, "title").filter(|t| !t.is_empty());
                    let lang_name = lang.as_deref().map(pretty_language);
                    let base_name = match (lang_name, title) {
                        (Some(l), Some(t)) if !t.to_ascii_lowercase().contains(&l.to_ascii_lowercase()) => {
                            format!("{} — {}", l, t)
                        }
                        (_, Some(t)) => t,
                        (Some(l), None) => l,
                        (None, None) => format!("Legenda #{}", sub_idx + 1),
                    };
                    probed.embedded_subtitles.push(EmbeddedSubMeta {
                        sub_index: sub_idx,
                        label: format!("{} (Embutida)", base_name),
                        language: lang,
                        codec,
                    });
                }
                sub_idx += 1;
            }
            _ => {}
        }
    }

    Some(probed)
}

/// Extract embedded text subtitle tracks (up to 8 prioritized tracks) in a single fast FFmpeg pass.
pub async fn extract_embedded_subtitles(
    path: &StdPath,
    subs: &[EmbeddedSubMeta],
) -> Vec<SubtitleEntry> {
    if subs.is_empty() {
        return Vec::new();
    }
    let Some(ffmpeg) = find_ffmpeg_binary() else {
        return Vec::new();
    };

    // Prioritize Portuguese, English, Spanish, Japanese, then remaining tracks (cap at 8 for speed)
    let mut selected: Vec<&EmbeddedSubMeta> = subs.iter().collect();
    selected.sort_by_key(|s| {
        match s
            .language
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "por" | "pt" | "pt-br" | "pob" => 0,
            "eng" | "en" => 1,
            "spa" | "es" => 2,
            "jpn" | "ja" => 3,
            _ => 4,
        }
    });
    selected.truncate(8);

    let tmp_dir = std::env::temp_dir().join(format!("cinesync_subs_{}", generate_secret_token(8)));
    if tokio::fs::create_dir_all(&tmp_dir).await.is_err() {
        return Vec::new();
    }

    let mut cmd = tokio::process::Command::new(ffmpeg);
    cmd.arg("-hide_banner")
        .arg("-loglevel")
        .arg("error")
        .arg("-y")
        .arg("-i")
        .arg(path);

    let mut out_files = Vec::new();
    for (i, sub) in selected.iter().enumerate() {
        let out_path = tmp_dir.join(format!("sub_{}.vtt", i));
        cmd.arg("-map")
            .arg(format!("0:s:{}", sub.sub_index))
            .arg("-f")
            .arg("webvtt")
            .arg(&out_path);
        out_files.push((sub, out_path));
    }

    let status = cmd
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .await;

    let mut entries = Vec::new();
    if status.map(|s| s.success()).unwrap_or(false) {
        for (sub, out_path) in out_files {
            if let Ok(vtt) = tokio::fs::read_to_string(&out_path).await {
                if vtt.contains("-->") {
                    entries.push(SubtitleEntry {
                        id: format!("emb_{}", generate_secret_token(6)),
                        label: sub.label.clone(),
                        vtt_content: vtt,
                        language: sub.language.clone(),
                        embedded: true,
                    });
                }
            }
        }
    }

    let _ = tokio::fs::remove_dir_all(&tmp_dir).await;
    entries
}

/// Convert an external `.ass`/`.ssa` subtitle file to WebVTT via FFmpeg (if available).
pub async fn convert_ass_to_vtt(path: &StdPath) -> Option<String> {
    let ffmpeg = find_ffmpeg_binary()?;
    let out = tokio::process::Command::new(ffmpeg)
        .args(["-hide_banner", "-loglevel", "error", "-i"])
        .arg(path)
        .args(["-f", "webvtt", "pipe:1"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .await
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).to_string())
    } else {
        None
    }
}

#[derive(Debug)]
struct HlsJob {
    dir: PathBuf,
    child: Option<Child>,
    error: Option<String>,
}

/// Per-room on-demand HLS (fMP4 + AAC stereo) remux/transcode manager.
/// Deduplicates FFmpeg processes per `(fingerprint, audio_track_index)` and cleans up temp files.
#[derive(Debug, Default)]
pub struct RoomHlsManager {
    jobs: HashMap<(String, usize), Arc<Mutex<HlsJob>>>,
}

impl RoomHlsManager {
    pub async fn reset(&mut self) {
        let old_jobs: Vec<_> = self.jobs.drain().map(|(_, j)| j).collect();
        for job_arc in old_jobs {
            let mut job = job_arc.lock().await;
            if let Some(mut child) = job.child.take() {
                let _ = child.kill().await;
            }
            let _ = tokio::fs::remove_dir_all(&job.dir).await;
        }
    }

    pub async fn ensure_hls_dir(
        &mut self,
        room_id: &str,
        fingerprint: &str,
        file_path: &StdPath,
        audio_idx: usize,
        video_remux_safe: bool,
    ) -> Result<PathBuf, String> {
        let key = (fingerprint.to_string(), audio_idx);
        if let Some(existing) = self.jobs.get(&key) {
            let job = existing.lock().await;
            if let Some(ref err) = job.error {
                return Err(err.clone());
            }
            return Ok(job.dir.clone());
        }

        let ffmpeg = find_ffmpeg_binary()
            .ok_or_else(|| "FFmpeg não encontrado para gerar stream HLS universal.".to_string())?;

        let fp_short: String = fingerprint
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .take(10)
            .collect();
        let dir = std::env::temp_dir()
            .join("cinesync_hls")
            .join(format!("{}_{}_a{}", room_id, fp_short, audio_idx));

        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| format!("Falha ao criar pasta temporária HLS: {}", e))?;

        let abs_input = tokio::fs::canonicalize(file_path)
            .await
            .unwrap_or_else(|_| file_path.to_path_buf());
        let abs_ffmpeg = tokio::fs::canonicalize(&ffmpeg)
            .await
            .unwrap_or_else(|_| ffmpeg.clone());

        let mut cmd = tokio::process::Command::new(&abs_ffmpeg);
        // CRITICAL: Run FFmpeg inside `dir` so `-hls_fmp4_init_filename init.mp4` is written
        // inside `dir` instead of the server's working directory!
        cmd.current_dir(&dir)
            .arg("-hide_banner")
            .arg("-loglevel")
            .arg("error")
            .arg("-y")
            .arg("-i")
            .arg(&abs_input)
            .arg("-map")
            .arg("0:v:0")
            .arg("-map")
            .arg(format!("0:a:{}?", audio_idx))
            .arg("-sn")
            .arg("-dn");

        if video_remux_safe {
            cmd.args(["-c:v", "copy"]);
        } else {
            cmd.args([
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-preset",
                "veryfast",
                "-crf",
                "22",
                "-profile:v",
                "high",
                "-level:v",
                "4.1",
                "-g",
                "96",
                "-keyint_min",
                "96",
                "-sc_threshold",
                "0",
            ]);
        }

        cmd.args([
            "-c:a",
            "aac",
            "-ac",
            "2",
            "-b:a",
            "192k",
            "-ar",
            "48000",
            "-f",
            "hls",
            "-hls_time",
            "4",
            "-hls_list_size",
            "0",
            "-hls_playlist_type",
            "event",
            "-hls_segment_type",
            "fmp4",
            "-hls_fmp4_init_filename",
            "init.mp4",
            "-hls_flags",
            "independent_segments+temp_file",
            "-hls_segment_filename",
            "seg_%05d.m4s",
            "index.m3u8",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

        let child = cmd
            .spawn()
            .map_err(|e| format!("Falha ao iniciar FFmpeg HLS: {}", e))?;

        info!(
            "Iniciando HLS fMP4 para sala {} (faixa áudio #{}, video_copy={}) em {}",
            room_id,
            audio_idx,
            video_remux_safe,
            dir.display()
        );

        let job = Arc::new(Mutex::new(HlsJob {
            dir: dir.clone(),
            child: Some(child),
            error: None,
        }));
        self.jobs.insert(key, job);
        Ok(dir)
    }

    pub async fn check_job_status(&self, fingerprint: &str, audio_idx: usize) -> Option<String> {
        let key = (fingerprint.to_string(), audio_idx);
        let job_arc = self.jobs.get(&key)?.clone();
        let mut job = job_arc.lock().await;
        if let Some(ref err) = job.error {
            return Some(err.clone());
        }
        if let Some(ref mut child) = job.child {
            if let Ok(Some(status)) = child.try_wait() {
                if !status.success() {
                    let mut err_msg = format!("FFmpeg encerrou com código {:?}", status.code());
                    if let Some(mut stderr) = child.stderr.take() {
                        use tokio::io::AsyncReadExt;
                        let mut buf = Vec::new();
                        let _ = stderr.read_to_end(&mut buf).await;
                        let s = String::from_utf8_lossy(&buf).trim().to_string();
                        if !s.is_empty() {
                            err_msg = format!("{}: {}", err_msg, s);
                        }
                    }
                    warn!("HLS FFmpeg falhou: {}", err_msg);
                    job.error = Some(err_msg.clone());
                    job.child = None;
                    return Some(err_msg);
                }
                job.child = None;
            }
        }
        None
    }
}

/// Serve on-demand HLS playlist (`index.m3u8`), fMP4 init (`init.mp4`), or media segment (`seg_XXXXX.m4s`).
pub async fn serve_room_hls(
    State(state): State<AppState>,
    Path((room_id, audio_seg, file_name)): Path<(String, String, String)>,
) -> Response {
    // Parse `a0`, `a1`, etc.
    let Some(idx_str) = audio_seg.strip_prefix('a') else {
        return (StatusCode::BAD_REQUEST, "Segmento de áudio inválido").into_response();
    };
    let Ok(audio_idx) = idx_str.parse::<usize>() else {
        return (StatusCode::BAD_REQUEST, "Índice de áudio inválido").into_response();
    };

    // Strict filename whitelist (prevents path traversal!)
    let valid_file = file_name == "index.m3u8"
        || file_name == "init.mp4"
        || (file_name.starts_with("seg_")
            && file_name.ends_with(".m4s")
            && file_name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.'));
    if !valid_file {
        return (StatusCode::BAD_REQUEST, "Arquivo HLS inválido").into_response();
    }

    let Some(room) = state.get_room(&room_id).await else {
        return (StatusCode::NOT_FOUND, "Sala não encontrada").into_response();
    };

    let (room_key, file_path, fingerprint, video_remux_safe, hls_mgr) = {
        let r = room.read().await;
        let Some(fp) = r.media_file_path.clone() else {
            return (StatusCode::NOT_FOUND, "Nenhuma mídia local carregada").into_response();
        };
        let Some(ref desc) = r.media else {
            return (StatusCode::NOT_FOUND, "Nenhuma mídia ativa").into_response();
        };
        (
            r.id.clone(),
            fp,
            desc.fingerprint.clone(),
            desc.video_remux_safe,
            r.hls.clone(),
        )
    };

    let dir = {
        let mut mgr = hls_mgr.lock().await;
        match mgr
            .ensure_hls_dir(&room_key, &fingerprint, &file_path, audio_idx, video_remux_safe)
            .await
        {
            Ok(d) => d,
            Err(e) => return (StatusCode::SERVICE_UNAVAILABLE, e).into_response(),
        }
    };

    let target = dir.join(&file_name);

    // Wait briefly if FFmpeg is still generating the initial playlist or requested segment
    let max_wait_ms = if file_name == "index.m3u8" { 15_000 } else { 8_000 };
    let start = std::time::Instant::now();
    while !target.is_file() {
        {
            let mgr = hls_mgr.lock().await;
            if let Some(err) = mgr.check_job_status(&fingerprint, audio_idx).await {
                return (StatusCode::INTERNAL_SERVER_ERROR, err).into_response();
            }
        }
        if start.elapsed().as_millis() as u64 >= max_wait_ms {
            return (
                StatusCode::GATEWAY_TIMEOUT,
                "Tempo esgotado aguardando segmento HLS do FFmpeg",
            )
                .into_response();
        }
        tokio::time::sleep(std::time::Duration::from_millis(75)).await;
    }

    let mut headers = HeaderMap::new();
    let (mime, cache) = if file_name.ends_with(".m3u8") {
        ("application/vnd.apple.mpegurl", "no-cache, no-store")
    } else if file_name.ends_with(".m4s") {
        ("video/iso.segment", "private, max-age=3600")
    } else {
        ("video/mp4", "private, max-age=3600")
    };
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(mime));
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));

    if file_name.ends_with(".m3u8") {
        match tokio::fs::read_to_string(&target).await {
            Ok(content) => (StatusCode::OK, headers, content).into_response(),
            Err(_) => (StatusCode::NOT_FOUND, "Playlist HLS indisponível").into_response(),
        }
    } else {
        match File::open(&target).await {
            Ok(f) => {
                let len = f.metadata().await.map(|m| m.len()).unwrap_or(0);
                if len > 0 {
                    if let Ok(hv) = HeaderValue::from_str(&len.to_string()) {
                        headers.insert(header::CONTENT_LENGTH, hv);
                    }
                }
                let stream = ReaderStream::with_capacity(f, 64 * 1024);
                (StatusCode::OK, headers, Body::from_stream(stream)).into_response()
            }
            Err(_) => (StatusCode::NOT_FOUND, "Segmento HLS não encontrado").into_response(),
        }
    }
}

fn tag_ci(tags: &HashMap<String, String>, key: &str) -> Option<String> {
    tags.iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(key))
        .map(|(_, v)| v.trim().to_string())
}

fn pretty_video_codec(c: &str) -> String {
    match c {
        "h264" => "H.264 / AVC".into(),
        "hevc" | "h265" => "H.265 / HEVC".into(),
        "vp9" => "VP9".into(),
        "vp8" => "VP8".into(),
        "av1" => "AV1".into(),
        "mpeg4" => "MPEG-4".into(),
        other => other.to_ascii_uppercase(),
    }
}

fn pretty_audio_codec(c: &str) -> String {
    match c {
        "aac" => "AAC".into(),
        "opus" => "Opus".into(),
        "vorbis" => "Vorbis".into(),
        "mp3" => "MP3".into(),
        "mp2" => "MP2".into(),
        "flac" => "FLAC".into(),
        "alac" => "ALAC".into(),
        "ac3" => "AC-3".into(),
        "eac3" => "E-AC-3".into(),
        "dts" | "dca" => "DTS".into(),
        "truehd" => "TrueHD".into(),
        other if other.starts_with("pcm_") => "PCM".into(),
        other if other.starts_with("adpcm_") => "ADPCM".into(),
        other => other.to_ascii_uppercase(),
    }
}

fn pretty_language(code: &str) -> String {
    match code.trim().to_ascii_lowercase().as_str() {
        "por" | "pt" | "pt-br" | "pob" | "pt_br" => "Português".into(),
        "eng" | "en" | "en-us" | "en-gb" => "Inglês".into(),
        "spa" | "es" | "es-la" => "Espanhol".into(),
        "jpn" | "ja" => "Japonês".into(),
        "fra" | "fre" | "fr" => "Francês".into(),
        "deu" | "ger" | "de" => "Alemão".into(),
        "ita" | "it" => "Italiano".into(),
        "kor" | "ko" => "Coreano".into(),
        "rus" | "ru" => "Russo".into(),
        "zho" | "chi" | "zh" => "Chinês".into(),
        other => other.to_ascii_uppercase(),
    }
}
