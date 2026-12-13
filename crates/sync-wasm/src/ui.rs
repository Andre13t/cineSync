use crate::dom;
use sync_core::{
    analyze_reaction_submissions, summarize_acoustic_reports, AcousticPulseReport, ChatMessage,
    MediaDescriptor, MediaSourceMode, PeerRole, PeerTelemetry, ReactionTestState,
    StressTestReport, SyncStatus,
};
use wasm_bindgen::prelude::*;
use wasm_bindgen::JsCast;

pub fn render_media_info(media: Option<&MediaDescriptor>, use_compat: bool) {
    let Some(m) = media else {
        dom::set_hidden("media-info-strip", true);
        dom::set_hidden("btn-toggle-compat", true);
        dom::set_hidden("subtitle-select", true);
        return;
    };

    dom::set_hidden("media-info-strip", false);
    dom::set_hidden(
        "btn-toggle-compat",
        !(m.ffmpeg_available && (m.hls_url.is_some() || m.compat_stream_url.is_some())),
    );
    if let Some(btn) = dom::el("btn-toggle-compat") {
        btn.set_text_content(Some(if use_compat {
            "Modo Universal HLS: ATIVO"
        } else {
            "Modo Universal (HLS)"
        }));
    }

    let mode_label = if use_compat && m.hls_url.is_some() {
        "HLS Universal (FFmpeg fMP4)"
    } else {
        match m.mode {
            MediaSourceMode::HostStream => "Stream Direto HTTP Range",
            MediaSourceMode::HostFfmpegCompat => "HLS Universal (FFmpeg fMP4)",
            MediaSourceMode::LocalFileSync => "Arquivo Local (0 Banda)",
            MediaSourceMode::CalibrationPattern => "Calibração WASM 60fps",
            MediaSourceMode::YouTube => "YouTube (0 Banda Host)",
            MediaSourceMode::RemoteProxy => "Link Remoto / Google Drive (Proxy Range)",
        }
    };

    let v_codecs = if m.inspection.video_codecs.is_empty() {
        "—".into()
    } else {
        m.inspection.video_codecs.join(", ")
    };
    let a_codecs = if m.inspection.audio_codecs.is_empty() {
        "—".into()
    } else {
        m.inspection.audio_codecs.join(", ")
    };

    let compat_badge = if m.inspection.needs_audio_transcode {
        r#"<span class="badge badge-warn">Áudio Convertido (HLS)</span>"#
    } else if m.inspection.chrome_native_likely && m.inspection.firefox_native_likely {
        r#"<span class="badge badge-ok">Compatível</span>"#
    } else if m.inspection.chrome_native_likely {
        r#"<span class="badge badge-muted">HLS no Firefox</span>"#
    } else {
        r#"<span class="badge badge-muted">Modo Universal</span>"#
    };

    let notes_html: String = m
        .inspection
        .notes
        .iter()
        .map(|n| format!(r#"<div class="tiny-muted" style="margin:0">• {}</div>"#, dom::escape_html(n)))
        .collect();

    let size_part = if m.file_size > 0 {
        format!("<code>{}</code>", dom::format_bytes(m.file_size))
    } else {
        String::new()
    };

    let audio_track_part = if m.audio_tracks.len() >= 2 {
        let active_lbl = m
            .audio_tracks
            .get(m.active_audio_track)
            .map(|t| t.label.as_str())
            .unwrap_or("Padrão");
        format!(
            r#"<span class="badge badge-ok">{} faixas · Ativa: {}</span>"#,
            m.audio_tracks.len(),
            dom::escape_html(active_lbl)
        )
    } else {
        String::new()
    };

    let html = format!(
        r#"<div class="media-tags">
            <strong>{}</strong>
            <span class="badge badge-host">{}</span>
            {}
            {}
            <code>{}</code>
            {}
            <span class="muted">Vídeo: {} | Áudio: {}</span>
        </div>
        {}"#,
        dom::escape_html(&m.title),
        mode_label,
        compat_badge,
        audio_track_part,
        dom::escape_html(&m.inspection.container),
        size_part,
        dom::escape_html(&v_codecs),
        dom::escape_html(&a_codecs),
        notes_html
    );
    dom::set_html("media-info-strip", &html);
}

pub fn sync_status_class_and_label(status: SyncStatus, unc_ms: f64) -> (&'static str, String) {
    match status {
        SyncStatus::Calibrating => (
            "sync-pill calibrating",
            "Calibrando relógio NTP...".into(),
        ),
        SyncStatus::Locked => (
            "sync-pill locked",
            format!("Sincronizado (±{:.1}ms)", unc_ms),
        ),
        SyncStatus::MicroWarp => (
            "sync-pill microwarp",
            "Ajuste suave PLL".into(),
        ),
        SyncStatus::Seeking => (
            "sync-pill buffering",
            "Realinhando frame...".into(),
        ),
        SyncStatus::Buffering => (
            "sync-pill buffering",
            "Sincronizando buffer...".into(),
        ),
        SyncStatus::Desynced => (
            "sync-pill desynced",
            "Dessincronizado".into(),
        ),
    }
}

pub fn render_peers<F: Fn(Option<String>) + Clone + 'static>(
    peers: &[PeerTelemetry],
    my_peer_id: &str,
    am_i_host: bool,
    on_toggle_provider: F,
) {
    dom::set_text("peer-count-badge", &peers.len().to_string());

    let mut roster_html = String::new();
    let mut tele_html = String::new();

    for p in peers {
        let is_me = p.peer_id == my_peer_id;
        let role_badge = if p.role == PeerRole::Host {
            r#"<span class="badge badge-host">HOST</span>"#
        } else if p.is_media_provider {
            r#"<span class="badge badge-ok">MÍDIA</span>"#
        } else {
            r#"<span class="badge badge-guest">CONVIDADO</span>"#
        };
        let status_badge = match p.status {
            SyncStatus::Locked => r#"<span class="badge badge-ok">LOCK</span>"#,
            SyncStatus::MicroWarp => r#"<span class="badge badge-host">PLL</span>"#,
            SyncStatus::Buffering | SyncStatus::Seeking => r#"<span class="badge badge-warn">BUF</span>"#,
            SyncStatus::Calibrating => r#"<span class="badge badge-muted">CAL</span>"#,
            SyncStatus::Desynced => r#"<span class="badge badge-bad">DESYNC</span>"#,
        };
        let local_badge = match p.local_file_matched {
            Some(true) => r#" <span class="badge badge-ok">Arq ✓</span>"#,
            Some(false) => r#" <span class="badge badge-bad">Arq ≠</span>"#,
            None => "",
        };
        let me_tag = if is_me { " (você)" } else { "" };

        // Host can authorize/revoke any non-host participant to supply/stream video for the room!
        let provider_btn = if am_i_host && p.role != PeerRole::Host {
            if p.is_media_provider {
                format!(
                    r#" <button class="btn btn-primary btn-xs btn-set-provider" data-peer="" title="Revogar permissão de fornecedor de mídia">✓ Mídia</button>"#
                )
            } else {
                format!(
                    r#" <button class="btn btn-ghost btn-xs btn-set-provider" data-peer="{}" title="Autorizar esta pessoa a enviar ou streamar o vídeo da sala">Enviar Vídeo</button>"#,
                    dom::escape_html(&p.peer_id)
                )
            }
        } else {
            String::new()
        };

        let buf_str = dom::format_buffer_duration_ms(p.buffered_ahead_ms);
        roster_html.push_str(&format!(
            r#"<div class="mini-row">
                <div>{} <strong>{}{}</strong>{}</div>
                <div>{} <code>Buf {}</code>{}</div>
            </div>"#,
            role_badge,
            dom::escape_html(&p.name),
            me_tag,
            local_badge,
            status_badge,
            buf_str,
            provider_btn
        ));

        tele_html.push_str(&format!(
            r#"<div class="mini-row">
                <div><strong>{}{}</strong> {}</div>
                <div><code>Buf {}</code> <code>RTT {:.0}ms</code> <code>Δ {:+.1}ms</code></div>
            </div>"#,
            dom::escape_html(&p.name),
            me_tag,
            status_badge,
            buf_str,
            p.rtt_ms,
            p.drift_ms
        ));
    }

    if roster_html.is_empty() {
        roster_html = r#"<div class="tiny-muted">Nenhum participante conectado.</div>"#.into();
    }
    dom::set_html("peers-roster-list", &roster_html);
    dom::set_html("telemetry-peers-list", &tele_html);

    if am_i_host {
        if let Ok(btns) = dom::document().query_selector_all(".btn-set-provider") {
            for i in 0..btns.length() {
                if let Some(node) = btns.item(i) {
                    if let Ok(el) = node.dyn_into::<web_sys::Element>() {
                        let pid_attr = el.get_attribute("data-peer").unwrap_or_default();
                        let cb_fn = on_toggle_provider.clone();
                        let cb = Closure::wrap(Box::new(move || {
                            let target = if pid_attr.is_empty() {
                                None
                            } else {
                                Some(pid_attr.clone())
                            };
                            cb_fn(target);
                        }) as Box<dyn FnMut()>);
                        let _ = el.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
                        cb.forget();
                    }
                }
            }
        }
    }
}

/// Render the always-visible per-participant buffer monitor at the top of the right sidebar.
/// Displays human-readable buffered time ahead (e.g. `18s`, `10m 24s`, `1h 12m`) plus full-file
/// download percentage so everyone can see how much of the movie each person already has loaded.
pub fn render_sidebar_buffers(
    peers: &[PeerTelemetry],
    my_peer_id: &str,
    min_buffer_secs: f64,
    duration_ms: f64,
) {
    dom::set_text(
        "sidebar-min-buf-badge",
        &format!("Mín: {:.0}s", min_buffer_secs),
    );

    if peers.is_empty() {
        dom::set_html(
            "sidebar-buffer-list",
            r#"<div class="tiny-muted" style="margin:0">Conectando...</div>"#,
        );
        return;
    }

    let min_ms = (min_buffer_secs * 1000.0).max(0.0);
    let mut html = String::new();
    let mut ready_count = 0usize;
    let mut i_am_ready = false;

    for p in peers {
        if p.user_ready {
            ready_count += 1;
        }
        let is_me = p.peer_id == my_peer_id;
        if is_me {
            i_am_ready = p.user_ready;
        }
        let me_tag = if is_me { " (você)" } else { "" };
        let role_icon = if p.role == PeerRole::Host { "● " } else { "○ " };
        let ready_pill = if p.user_ready {
            r#"<span class="sbuf-ready-pill">PRONTO ✓</span>"#
        } else {
            ""
        };
        let buf_ms = p.buffered_ahead_ms.max(0.0);
        let dur_txt = dom::format_buffer_duration_ms(buf_ms);

        let (label, bar_pct, cls) = if p.fully_cached {
            (format!("{} · 100% ✓", dur_txt), 100.0_f64, "full")
        } else if p.download_progress_pct > 0.5 {
            let pct = (p.download_progress_pct as f64).clamp(0.0, 100.0);
            let cls = if buf_ms + 250.0 < min_ms && min_ms > 0.0 {
                "low"
            } else {
                ""
            };
            (format!("{} · {:.0}%", dur_txt, pct), pct, cls)
        } else {
            let scale_ms = if duration_ms > 0.0 {
                duration_ms
            } else {
                (min_ms * 2.0).max(60_000.0)
            };
            let pct = ((buf_ms / scale_ms) * 100.0).clamp(0.0, 100.0);
            let cls = if buf_ms + 250.0 < min_ms && min_ms > 0.0 {
                "low"
            } else {
                ""
            };
            (dur_txt, pct, cls)
        };

        html.push_str(&format!(
            r#"<div class="sbuf-row">
                <div class="sbuf-top">
                    <span class="sbuf-name">{}{}{}{}</span>
                    <span class="sbuf-val {}">{}</span>
                </div>
                <div class="sbuf-track"><div class="sbuf-fill {}" style="width:{:.1}%"></div></div>
            </div>"#,
            role_icon,
            dom::escape_html(&p.name),
            me_tag,
            ready_pill,
            cls,
            label,
            cls,
            bar_pct
        ));
    }

    dom::set_html("sidebar-buffer-list", &html);

    let total = peers.len();
    let all_ready = total > 0 && ready_count == total;
    dom::set_text(
        "ready-count-badge",
        &if all_ready {
            format!("✓ Todos prontos ({}/{})", ready_count, total)
        } else {
            format!("Prontos: {}/{}", ready_count, total)
        },
    );
    dom::set_class(
        "ready-count-badge",
        if all_ready {
            "ready-count-badge all-ready"
        } else {
            "ready-count-badge"
        },
    );
    dom::set_text(
        "btn-toggle-user-ready",
        if i_am_ready {
            "✓ Estou Pronto"
        } else {
            "Marcar Pronto"
        },
    );
    dom::set_class(
        "btn-toggle-user-ready",
        if i_am_ready {
            "btn btn-primary btn-xs ready-toggle-btn is-ready"
        } else {
            "btn btn-ghost btn-xs ready-toggle-btn"
        },
    );
}

pub fn render_buffer_overlay(
    show: bool,
    peers: &[PeerTelemetry],
    target_secs: f64,
    barrier_seq: u64,
    can_force: bool,
) {
    dom::set_hidden("stage-buffer-overlay", !show);
    if !show {
        return;
    }
    dom::set_text(
        "buffer-overlay-title",
        &format!("Pré-carregando buffer (meta: {:.0}s)", target_secs),
    );
    dom::set_hidden("btn-force-play-barrier", !can_force);

    let denom = target_secs.max(1.0);
    let mut html = String::new();
    for p in peers {
        let secs = (p.buffered_ahead_ms / 1000.0).max(0.0);
        let ready = p.ready_seq >= barrier_seq;
        let pct = if ready {
            100.0
        } else {
            ((secs / denom) * 100.0).clamp(0.0, 100.0)
        };
        let status_txt = if ready {
            format!("{:.1}s / {:.0}s ✓ Pronto", secs, target_secs)
        } else {
            format!("{:.1}s / {:.0}s ({:.0}%)", secs, target_secs, pct)
        };
        let bar_cls = if ready { "buf-bar-fill ready" } else { "buf-bar-fill" };
        html.push_str(&format!(
            r#"<div class="buf-peer-row">
                <div class="row-between">
                    <span><strong>{}</strong></span>
                    <code>{}</code>
                </div>
                <div class="buf-bar-track"><div class="{}" style="width:{:.0}%"></div></div>
            </div>"#,
            dom::escape_html(&p.name),
            status_txt,
            bar_cls,
            pct
        ));
    }
    dom::set_html("buffer-peers-progress", &html);
}

pub fn render_acoustic_reports(reports: &[AcousticPulseReport]) {
    if reports.is_empty() {
        dom::set_html("acoustic-reports-list", "");
        return;
    }
    let summary = summarize_acoustic_reports(reports);
    let mut html = String::new();
    for (name, med) in &summary {
        html.push_str(&format!(
            r#"<div class="mini-row">
                <span><strong>{}</strong> (mediana acústica)</span>
                <code>{:+.1} ms</code>
            </div>"#,
            dom::escape_html(name),
            med
        ));
    }
    for r in reports.iter().rev().take(4) {
        html.push_str(&format!(
            r#"<div class="mini-row">
                <span class="muted">Batida #{} — {}</span>
                <code>{:+.1} ms (pico {:.0}%)</code>
            </div>"#,
            r.beat_index + 1,
            dom::escape_html(&r.peer_name),
            r.offset_ms,
            (r.peak_level * 100.0).min(100.0)
        ));
    }
    dom::set_html("acoustic-reports-list", &html);
}

pub fn render_reaction_analysis<F: Fn(f64) + 'static>(
    test: Option<&ReactionTestState>,
    my_peer_id: &str,
    on_apply_suggested: F,
) {
    let Some(t) = test else {
        dom::set_hidden("reaction-verdict-box", true);
        dom::set_html("reaction-table", "");
        return;
    };

    if t.submissions.is_empty() {
        dom::set_hidden("reaction-verdict-box", true);
        dom::set_html("reaction-table", "");
        return;
    }

    let analysis = analyze_reaction_submissions(&t.submissions);
    dom::set_hidden("reaction-verdict-box", false);

    let box_class = match analysis.verdict.as_str() {
        "EXCELENTE" => "verdict-box pass",
        "AJUSTE RECOMENDADO" => "verdict-box warn",
        _ => "verdict-box",
    };
    dom::set_class("reaction-verdict-box", box_class);

    let my_summary = analysis
        .peer_summaries
        .iter()
        .find(|p| p.peer_id == my_peer_id);
    let suggested = my_summary
        .map(|s| s.suggested_offset_delta_ms)
        .filter(|d| d.abs() >= 15.0);

    let mut box_html = format!(
        r#"<div class="row-between"><strong>Veredito: {}</strong><code>Δ {:.0} ms</code></div>
           <div class="tiny-muted" style="margin:4px 0 0">{}</div>"#,
        dom::escape_html(&analysis.verdict),
        analysis.inter_peer_spread_ms,
        dom::escape_html(&analysis.explanation)
    );
    if let Some(delta) = suggested {
        box_html.push_str(&format!(
            r#"<button id="btn-apply-suggested-offset" class="btn btn-emerald btn-xs mt-6">Aplicar Compensação Sugerida ({:+.0} ms)</button>"#,
            delta
        ));
    }
    dom::set_html("reaction-verdict-box", &box_html);

    if let Some(delta) = suggested {
        if let Some(btn) = dom::el("btn-apply-suggested-offset") {
            let cb = Closure::once(Box::new(move || {
                on_apply_suggested(delta);
            }) as Box<dyn FnOnce()>);
            let _ = btn.add_event_listener_with_callback("click", cb.as_ref().unchecked_ref());
            cb.forget();
        }
    }

    let mut rows = String::new();
    for s in &analysis.peer_summaries {
        let lag_str = if s.relative_lag_ms.abs() < 5.0 {
            "ref".into()
        } else {
            format!("{:+.0}ms", s.relative_lag_ms)
        };
        rows.push_str(&format!(
            r#"<div class="mini-row">
                <span><strong>{}</strong> ({}x)</span>
                <div><code>{:.0}ms</code> <span class="muted">({})</span></div>
            </div>"#,
            dom::escape_html(&s.peer_name),
            s.rounds_completed,
            s.median_reaction_ms,
            lag_str
        ));
    }
    dom::set_html("reaction-table", &rows);
}

pub fn render_stress_report(report: Option<&StressTestReport>) {
    let Some(r) = report else {
        dom::set_hidden("stress-report-box", true);
        return;
    };
    dom::set_hidden("stress-report-box", false);
    let cls = if !r.completed {
        "stress-box"
    } else if r.passed {
        "stress-box pass"
    } else {
        "stress-box warn"
    };
    dom::set_class("stress-report-box", cls);

    let notes_html: String = r
        .notes
        .iter()
        .map(|n| format!(r#"<div class="tiny-muted" style="margin:2px 0">• {}</div>"#, dom::escape_html(n)))
        .collect();

    let metrics = if r.completed {
        format!(
            r#"<div class="btn-row mt-6">
                <code>Relógio ≤ ±{:.1}ms</code>
                <code>Max Drift {:.1}ms</code>
                <code>Spread {:.1}ms</code>
            </div>"#,
            r.max_clock_uncertainty_ms, r.max_peer_drift_ms, r.max_inter_peer_spread_ms
        )
    } else {
        String::new()
    };

    dom::set_html(
        "stress-report-box",
        &format!(
            r#"<strong>{}</strong>{}{}"#,
            dom::escape_html(&r.phase),
            metrics,
            notes_html
        ),
    );
}

pub fn render_chat(messages: &[ChatMessage]) {
    let mut html = String::new();
    for m in messages {
        let time_tag = m
            .media_ms
            .map(|ms| format!("@ {}", dom::format_time_ms(ms)))
            .unwrap_or_default();
        html.push_str(&format!(
            r#"<div class="chat-msg">
                <div class="chat-meta"><strong>{}</strong><span>{}</span></div>
                <div>{}</div>
            </div>"#,
            dom::escape_html(&m.sender),
            time_tag,
            dom::escape_html(&m.text)
        ));
    }
    dom::set_html("chat-messages", &html);
    if let Some(el) = dom::el("chat-messages") {
        el.set_scroll_top(el.scroll_height());
    }
}
