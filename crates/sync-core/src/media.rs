use crate::protocol::MediaInspection;

/// Compute a fast deterministic 64-bit FNV-1a fingerprint from file size + header/tail bytes.
/// Used to verify that two participants loading a local `.mkv`/`.mp4` have the exact same file!
pub fn compute_media_fingerprint(file_size: u64, head: &[u8], tail: &[u8]) -> String {
    let mut hash: u64 = 0xcbf29ce484222325;
    let prime: u64 = 0x100000001b3;

    for b in file_size.to_le_bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(prime);
    }
    for &b in head {
        hash ^= b as u64;
        hash = hash.wrapping_mul(prime);
    }
    for &b in tail {
        hash ^= b as u64;
        hash = hash.wrapping_mul(prime);
    }
    format!("{:016x}-{:x}", hash, file_size)
}

/// Inspect container magic bytes and codec identifiers in pure Rust (works on both native & WASM!).
/// Supports Matroska (`.mkv`, `.mka`, `.mpk`, `.webm`), ISO-BMFF (`.mp4`, `.m4v`, `.mov`),
/// Ogg (`.ogv`, `.ogg`), AVI (`.avi`), MPEG-TS, MP3, FLAC, WAV.
pub fn inspect_media_header(file_name: &str, header_bytes: &[u8]) -> MediaInspection {
    let ext = file_name
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();

    let mut info = MediaInspection::default();

    // 1. Magic-byte container detection (overrides misleading extensions like .mpk)
    if header_bytes.len() >= 4 && header_bytes[0..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        // EBML container: Matroska (.mkv/.mpk) or WebM (.webm)
        let is_webm = contains_bytes(header_bytes, b"webm") && !contains_bytes(header_bytes, b"matroska");
        info.container = if is_webm {
            "WebM (EBML)".into()
        } else {
            "Matroska (MKV / EBML)".into()
        };
        // Chrome/Edge play MKV reliably when served as video/webm if codecs are supported!
        info.mime_type = "video/webm".into();
        detect_mkv_codecs(header_bytes, &mut info);
    } else if header_bytes.len() >= 12 && &header_bytes[4..8] == b"ftyp" {
        let brand = String::from_utf8_lossy(&header_bytes[8..12]).to_string();
        info.container = format!("MP4 / ISO-BMFF ({})", brand.trim());
        info.mime_type = "video/mp4".into();
        detect_mp4_codecs(header_bytes, &mut info);
    } else if header_bytes.len() >= 4 && &header_bytes[0..4] == b"OggS" {
        info.container = "Ogg".into();
        info.mime_type = "video/ogg".into();
        info.chrome_native_likely = true;
        info.firefox_native_likely = true;
    } else if header_bytes.len() >= 12 && &header_bytes[0..4] == b"RIFF" && &header_bytes[8..12] == b"AVI " {
        info.container = "AVI (RIFF)".into();
        info.mime_type = "video/x-msvideo".into();
        info.chrome_native_likely = false;
        info.firefox_native_likely = false;
        info.notes.push("AVI raramente toca direto no navegador; use Modo Compatibilidade FFmpeg ou converta para MP4/MKV.".into());
    } else if header_bytes.len() >= 4 && &header_bytes[0..4] == b"fLaC" {
        info.container = "FLAC Audio".into();
        info.mime_type = "audio/flac".into();
        info.audio_codecs.push("FLAC".into());
        info.chrome_native_likely = true;
        info.firefox_native_likely = true;
    } else if header_bytes.len() >= 12 && &header_bytes[0..4] == b"RIFF" && &header_bytes[8..12] == b"WAVE" {
        info.container = "WAV Audio".into();
        info.mime_type = "audio/wav".into();
        info.audio_codecs.push("PCM".into());
        info.chrome_native_likely = true;
        info.firefox_native_likely = true;
    } else {
        // Fallback by extension
        match ext.as_str() {
            "mkv" | "mpk" | "mka" => {
                info.container = format!("Matroska (.{})", ext);
                info.mime_type = "video/webm".into();
                info.chrome_native_likely = true;
                info.firefox_native_likely = false;
            }
            "webm" => {
                info.container = "WebM".into();
                info.mime_type = "video/webm".into();
                info.chrome_native_likely = true;
                info.firefox_native_likely = true;
            }
            "mp4" | "m4v" | "mov" => {
                info.container = format!("MP4/MOV (.{})", ext);
                info.mime_type = "video/mp4".into();
                info.chrome_native_likely = true;
                info.firefox_native_likely = true;
            }
            "mp3" => {
                info.container = "MP3 Audio".into();
                info.mime_type = "audio/mpeg".into();
                info.chrome_native_likely = true;
                info.firefox_native_likely = true;
            }
            "ogg" | "ogv" => {
                info.container = "Ogg".into();
                info.mime_type = "video/ogg".into();
                info.chrome_native_likely = true;
                info.firefox_native_likely = true;
            }
            _ => {
                info.container = format!("Mídia (.{})", ext);
                info.mime_type = "application/octet-stream".into();
                info.chrome_native_likely = false;
                info.firefox_native_likely = false;
            }
        }
    }

    if info.notes.is_empty() {
        if info.chrome_native_likely && info.firefox_native_likely {
            info.notes.push("Compatível nativamente com Chrome, Edge e Firefox.".into());
        } else if info.chrome_native_likely {
            info.notes.push("Compatível nativamente no Chrome/Edge. Para Firefox ou áudio AC3/DTS, ative o Modo FFmpeg.".into());
        }
    }

    info
}

fn detect_mkv_codecs(bytes: &[u8], info: &mut MediaInspection) {
    let video_sigs: &[(&[u8], &str)] = &[
        (b"V_MPEG4/ISO/AVC", "H.264 / AVC"),
        (b"V_MPEGH/ISO/HEVC", "H.265 / HEVC"),
        (b"V_VP9", "VP9"),
        (b"V_VP8", "VP8"),
        (b"V_AV1", "AV1"),
        (b"V_MPEG4/ISO/ASP", "MPEG-4 ASP"),
    ];
    for (sig, name) in video_sigs {
        if contains_bytes(bytes, sig) {
            info.video_codecs.push((*name).into());
        }
    }

    let audio_sigs: &[(&[u8], &str, bool)] = &[
        (b"A_AAC", "AAC", false),
        (b"A_OPUS", "Opus", false),
        (b"A_VORBIS", "Vorbis", false),
        (b"A_FLAC", "FLAC", false),
        (b"A_MPEG/L3", "MP3", false),
        (b"A_AC3", "AC-3 (Dolby Digital)", true),
        (b"A_EAC3", "E-AC-3 (Dolby Digital+)", true),
        (b"A_DTS", "DTS", true),
        (b"A_TRUEHD", "Dolby TrueHD", true),
    ];
    let mut has_browser_audio = false;
    let mut has_incompatible_audio = false;
    for (sig, name, needs_transcode) in audio_sigs {
        if contains_bytes(bytes, sig) {
            info.audio_codecs.push((*name).into());
            if *needs_transcode {
                has_incompatible_audio = true;
            } else {
                has_browser_audio = true;
            }
        }
    }

    let sub_sigs: &[(&[u8], &str)] = &[
        (b"S_TEXT/UTF8", "SRT (UTF-8)"),
        (b"S_TEXT/ASS", "ASS / SSA"),
        (b"S_TEXT/WEBVTT", "WebVTT"),
        (b"S_HDMV/PGS", "PGS (Blu-ray)"),
    ];
    for (sig, name) in sub_sigs {
        if contains_bytes(bytes, sig) {
            info.subtitle_tracks.push((*name).into());
        }
    }

    info.needs_audio_transcode = has_incompatible_audio && !has_browser_audio;
    let is_webm = info.container.starts_with("WebM");
    let has_hevc = info.video_codecs.iter().any(|c| c.contains("HEVC"));

    info.chrome_native_likely = !info.needs_audio_transcode;
    info.firefox_native_likely = is_webm && !has_hevc && !info.needs_audio_transcode;

    if info.needs_audio_transcode {
        info.notes.push(
            "Áudio AC-3/E-AC-3/DTS detectado no MKV: navegadores geralmente ficam mudos sem transcodificação de áudio. Ative 'Modo Compatibilidade FFmpeg' ou remuxe o áudio para AAC/Opus.".into(),
        );
    }
    if has_hevc {
        info.notes.push(
            "Vídeo H.265/HEVC detectado: requer Chrome/Edge atualizado com aceleração de hardware ou remux.".into(),
        );
    }
    if !info.subtitle_tracks.is_empty() {
        info.notes.push(format!(
            "Legendas embutidas detectadas ({}). Você pode carregar um .srt/.vtt externo para legenda sincronizada.",
            info.subtitle_tracks.join(", ")
        ));
    }
}

fn detect_mp4_codecs(bytes: &[u8], info: &mut MediaInspection) {
    let v_tags: &[(&[u8], &str)] = &[
        (b"avc1", "H.264 / AVC"),
        (b"hvc1", "H.265 / HEVC"),
        (b"hev1", "H.265 / HEVC"),
        (b"vp09", "VP9"),
        (b"av01", "AV1"),
    ];
    for (tag, name) in v_tags {
        if contains_bytes(bytes, tag) && !info.video_codecs.iter().any(|x| x == name) {
            info.video_codecs.push((*name).into());
        }
    }
    let a_tags: &[(&[u8], &str, bool)] = &[
        (b"mp4a", "AAC", false),
        (b"Opus", "Opus", false),
        (b"ac-3", "AC-3", true),
        (b"ec-3", "E-AC-3", true),
    ];
    let mut bad = false;
    let mut good = false;
    for (tag, name, needs) in a_tags {
        if contains_bytes(bytes, tag) && !info.audio_codecs.iter().any(|x| x == name) {
            info.audio_codecs.push((*name).into());
            if *needs {
                bad = true;
            } else {
                good = true;
            }
        }
    }
    info.needs_audio_transcode = bad && !good;
    info.chrome_native_likely = !info.needs_audio_transcode;
    info.firefox_native_likely = !info.needs_audio_transcode
        && !info.video_codecs.iter().any(|c| c.contains("HEVC"));
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Pure-Rust converter from SubRip (`.srt`) subtitles to HTML5 WebVTT (`.vtt`).
pub fn srt_to_webvtt(srt: &str) -> String {
    let cleaned = srt.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let mut out = String::with_capacity(cleaned.len() + 32);
    out.push_str("WEBVTT\n\n");

    for block in cleaned.split("\n\n") {
        let lines: Vec<&str> = block.lines().map(|l| l.trim_end()).collect();
        if lines.is_empty() {
            continue;
        }
        let mut idx = 0;
        // Skip optional numeric cue index line
        if lines.len() >= 2 && lines[0].trim().chars().all(|c| c.is_ascii_digit()) {
            idx = 1;
        }
        if idx >= lines.len() {
            continue;
        }
        let timing_line = lines[idx];
        if !timing_line.contains("-->") {
            continue;
        }
        let vtt_timing = timing_line.replace(',', ".");
        out.push_str(&vtt_timing);
        out.push('\n');
        for text_line in &lines[idx + 1..] {
            out.push_str(text_line);
            out.push('\n');
        }
        out.push('\n');
    }
    out
}

/// Returns true if a file extension looks like a supported media file.
pub fn is_supported_media_extension(file_name: &str) -> bool {
    let ext = file_name
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    matches!(
        ext.as_str(),
        "mkv" | "mp4" | "mpk" | "webm" | "mov" | "m4v" | "avi" | "ogv" | "ogg" | "ts" | "m2ts"
            | "mp3" | "flac" | "wav" | "mka" | "opus"
    )
}

/// Parsed external media link pasted by the Host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteMediaLink {
    YouTube {
        video_id: String,
        start_secs: Option<u64>,
    },
    GoogleDrive {
        file_id: String,
    },
    DirectUrl {
        url: String,
    },
}

/// Pure-Rust parser supporting YouTube links (watch, youtu.be, shorts, live, embed, music),
/// Google Drive file links (`/file/d/<ID>`, `open?id=<ID>`, `uc?id=<ID>`, `usercontent`),
/// and direct HTTP/HTTPS media URLs.
pub fn parse_remote_media_link(raw: &str) -> Result<RemoteMediaLink, String> {
    let input = raw.trim();
    if input.is_empty() {
        return Err("Cole um link do YouTube, Google Drive ou URL direta de vídeo.".into());
    }

    // Bare 11-character YouTube ID
    if is_valid_youtube_id(input) && !input.contains('.') && !input.contains('/') {
        return Ok(RemoteMediaLink::YouTube {
            video_id: input.to_string(),
            start_secs: None,
        });
    }

    let normalized = if input.starts_with("http://") || input.starts_with("https://") {
        input.to_string()
    } else if input.contains("youtube.com")
        || input.contains("youtu.be")
        || input.contains("drive.google.com")
        || input.contains("drive.usercontent.google.com")
    {
        format!("https://{}", input)
    } else {
        return Err("Link inválido. Use uma URL começando com https:// (YouTube, Google Drive ou link direto de vídeo).".into());
    };

    let without_scheme = normalized
        .strip_prefix("https://")
        .or_else(|| normalized.strip_prefix("http://"))
        .unwrap_or(&normalized);

    let (host_port, path_and_query) = match without_scheme.find('/') {
        Some(idx) => (&without_scheme[..idx], &without_scheme[idx..]),
        None => (without_scheme, ""),
    };
    let host = host_port
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();

    let (path, query) = match path_and_query.split_once('?') {
        Some((p, q)) => (p, q.split('#').next().unwrap_or("")),
        None => (path_and_query.split('#').next().unwrap_or(""), ""),
    };

    // 1. YouTube
    if host == "youtu.be" || host == "www.youtu.be" {
        let seg = path.trim_start_matches('/').split('/').next().unwrap_or("");
        if is_valid_youtube_id(seg) {
            return Ok(RemoteMediaLink::YouTube {
                video_id: seg.to_string(),
                start_secs: extract_yt_start_secs(query),
            });
        }
        return Err("Não foi possível extrair o ID do vídeo neste link youtu.be.".into());
    }

    if host == "youtube.com" || host.ends_with(".youtube.com") || host == "youtube-nocookie.com" || host.ends_with(".youtube-nocookie.com") {
        if let Some(v) = query_param(query, "v") {
            if is_valid_youtube_id(&v) {
                return Ok(RemoteMediaLink::YouTube {
                    video_id: v,
                    start_secs: extract_yt_start_secs(query),
                });
            }
        }
        let segs: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        if segs.len() >= 2 && matches!(segs[0], "embed" | "shorts" | "live" | "v") {
            if is_valid_youtube_id(segs[1]) {
                return Ok(RemoteMediaLink::YouTube {
                    video_id: segs[1].to_string(),
                    start_secs: extract_yt_start_secs(query),
                });
            }
        }
        return Err("Link do YouTube inválido ou sem ID de vídeo (ex.: youtube.com/watch?v=...).".into());
    }

    // 2. Google Drive
    if host == "drive.google.com" || host == "drive.usercontent.google.com" || host == "docs.google.com" {
        let segs: Vec<&str> = path.trim_start_matches('/').split('/').collect();
        // /file/d/<FILE_ID>/view or /file/u/0/d/<FILE_ID>/view
        for i in 0..segs.len() {
            if segs[i] == "d" {
                if let Some(id) = segs.get(i + 1) {
                    if is_valid_gdrive_id(id) {
                        return Ok(RemoteMediaLink::GoogleDrive {
                            file_id: (*id).to_string(),
                        });
                    }
                }
            }
        }
        if let Some(id) = query_param(query, "id") {
            if is_valid_gdrive_id(&id) {
                return Ok(RemoteMediaLink::GoogleDrive { file_id: id });
            }
        }
        return Err("Não foi possível encontrar o ID do arquivo neste link do Google Drive (use o link de compartilhamento do arquivo).".into());
    }

    // 3. Direct HTTP/HTTPS video URL
    Ok(RemoteMediaLink::DirectUrl { url: normalized })
}

fn is_valid_youtube_id(s: &str) -> bool {
    s.len() == 11
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_valid_gdrive_id(s: &str) -> bool {
    (10..=128).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn query_param(query: &str, key: &str) -> Option<String> {
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            if k == key && !v.is_empty() {
                return Some(v.to_string());
            }
        }
    }
    None
}

fn extract_yt_start_secs(query: &str) -> Option<u64> {
    let raw = query_param(query, "t").or_else(|| query_param(query, "start"))?;
    if let Ok(n) = raw.trim_end_matches('s').parse::<u64>() {
        return Some(n);
    }
    // Parse formats like 1h2m30s or 5m10s
    let mut total = 0u64;
    let mut num = 0u64;
    let mut any = false;
    for ch in raw.chars() {
        if let Some(d) = ch.to_digit(10) {
            num = num * 10 + d as u64;
            any = true;
        } else {
            match ch {
                'h' | 'H' => total += num * 3600,
                'm' | 'M' => total += num * 60,
                's' | 'S' => total += num,
                _ => return None,
            }
            num = 0;
        }
    }
    if any {
        Some(total + num)
    } else {
        None
    }
}
