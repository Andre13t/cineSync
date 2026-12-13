use crate::state::{generate_secret_token, new_peer_telemetry, AppState, PeerEntry, Room};
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{State, WebSocketUpgrade};
use axum::response::IntoResponse;
use futures_util::{SinkExt, StreamExt};
use rand::Rng;
use std::sync::Arc;
use std::time::Duration;
use sync_core::{
    compute_median_delay_ms, AcousticPulseReport, ChatMessage, ClientMessage, LiveMarkerState,
    MediaDescriptor, MediaInspection, MediaSourceMode, PeerRole, PlaybackTimeline,
    ReactionSubmission, ReactionTestState, RoomMode, ServerMessage, StressTestReport,
    SyncPulseState, SyncStatus,
};
use tokio::sync::{mpsc, RwLock};
use tracing::{debug, warn};

pub async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<AppState>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(socket: WebSocket, state: AppState) {
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<ServerMessage>();

    // Writer task serializes ServerMessages onto the WebSocket
    let writer = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            if let Ok(json) = serde_json::to_string(&msg) {
                if ws_tx.send(Message::Text(json.into())).await.is_err() {
                    break;
                }
            }
        }
    });

    let peer_id = format!("p_{}", generate_secret_token(8));
    let mut current_room: Option<(String, Arc<RwLock<Room>>, PeerRole, String)> = None;

    while let Some(Ok(frame)) = ws_rx.next().await {
        // Capture receive timestamp immediately for minimum NTP jitter!
        let t1_server_ms = state.server_now_ms();

        let text = match frame {
            Message::Text(t) => t,
            Message::Close(_) => break,
            Message::Ping(_) | Message::Pong(_) | Message::Binary(_) => continue,
        };

        let msg: ClientMessage = match serde_json::from_str(&text) {
            Ok(m) => m,
            Err(e) => {
                debug!("Invalid WS message: {}", e);
                continue;
            }
        };

        // Fast-path: ClockPing bypasses all room locks for sub-millisecond server timestamping!
        if let ClientMessage::ClockPing { seq, t0_client_ms } = msg {
            let t2_server_ms = state.server_now_ms();
            let _ = tx.send(ServerMessage::ClockPong {
                seq,
                t0_client_ms,
                t1_server_ms,
                t2_server_ms,
            });
            continue;
        }

        // Handle Join
        if let ClientMessage::Join {
            room_id,
            name,
            host_token,
            password,
        } = msg
        {
            let Some(room_arc) = state.get_room(&room_id).await else {
                let _ = tx.send(ServerMessage::Error {
                    message: format!("Sala '{}' não encontrada.", room_id),
                });
                continue;
            };

            // Leave previous room if rejoining
            if let Some((_, prev_room, _, _)) = current_room.take() {
                leave_room(&prev_room, &peer_id, state.server_now_ms()).await;
            }

            let clean_name = if name.trim().is_empty() {
                format!("Convidado {}", &peer_id[2..6])
            } else {
                name.trim().chars().take(28).collect()
            };

            let mut room = room_arc.write().await;
            let is_host = host_token
                .as_deref()
                .map(|t| !t.is_empty() && t == room.host_token)
                .unwrap_or(false);

            if !is_host {
                if let Some(ref req_pw) = room.password {
                    if password.as_deref().unwrap_or("") != req_pw {
                        let _ = tx.send(ServerMessage::Error {
                            message: "Senha da sala incorreta.".into(),
                        });
                        continue;
                    }
                }
            }

            let role = if is_host {
                PeerRole::Host
            } else {
                PeerRole::Guest
            };

            let telemetry = new_peer_telemetry(peer_id.clone(), clean_name.clone(), role);
            room.peers.insert(
                peer_id.clone(),
                PeerEntry {
                    telemetry,
                    tx: tx.clone(),
                },
            );

            let now_ms = state.server_now_ms();
            let snapshot = room.snapshot(now_ms);
            let _ = tx.send(ServerMessage::Joined {
                peer_id: peer_id.clone(),
                role,
                snapshot,
            });

            let peers = room.peer_list();
            room.broadcast(ServerMessage::PeersUpdated {
                peers,
                server_now_ms: now_ms,
            });

            let room_key = room.id.clone();
            drop(room);
            current_room = Some((room_key, room_arc, role, clean_name));
            continue;
        }

        let Some((_, ref room_arc, role, ref peer_name)) = current_room else {
            let _ = tx.send(ServerMessage::Error {
                message: "Entre em uma sala antes de enviar comandos.".into(),
            });
            continue;
        };

        handle_room_message(
            &state,
            room_arc,
            &peer_id,
            peer_name,
            role,
            msg,
            &tx,
        )
        .await;
    }

    if let Some((_, room_arc, _, _)) = current_room.take() {
        leave_room(&room_arc, &peer_id, state.server_now_ms()).await;
    }
    writer.abort();
}

async fn leave_room(room_arc: &Arc<RwLock<Room>>, peer_id: &str, now_ms: f64) {
    let mut room = room_arc.write().await;
    room.peers.remove(peer_id);
    if room.media_provider_peer_id.as_deref() == Some(peer_id) {
        room.media_provider_peer_id = None;
        room.broadcast(ServerMessage::MediaProviderUpdated {
            peer_id: None,
            peer_name: None,
            provider_token: None,
        });
    }
    let peers = room.peer_list();
    room.broadcast(ServerMessage::PeersUpdated {
        peers,
        server_now_ms: now_ms,
    });
}

fn can_control(role: PeerRole, room: &Room) -> bool {
    role == PeerRole::Host || room.settings.guests_can_control
}

async fn handle_room_message(
    state: &AppState,
    room_arc: &Arc<RwLock<Room>>,
    peer_id: &str,
    peer_name: &str,
    role: PeerRole,
    msg: ClientMessage,
    tx: &mpsc::UnboundedSender<ServerMessage>,
) {
    match msg {
        ClientMessage::RequestPlay {
            media_ms,
            playback_rate,
        } => {
            let mut room = room_arc.write().await;
            if !can_control(role, &room) {
                let _ = tx.send(ServerMessage::Error {
                    message: "Apenas o Host pode controlar a reprodução (ative 'Todos controlam' nas opções).".into(),
                });
                return;
            }
            let rate = playback_rate
                .unwrap_or(room.timeline.playback_rate)
                .clamp(0.5, 2.0);
            initiate_play_or_barrier(state, room_arc, &mut room, media_ms.max(0.0), rate, "play");
        }

        ClientMessage::RequestPause { media_ms } => {
            let mut room = room_arc.write().await;
            if !can_control(role, &room) {
                let _ = tx.send(ServerMessage::Error {
                    message: "Apenas o Host pode pausar.".into(),
                });
                return;
            }
            let now = state.server_now_ms();
            room.timeline.seq += 1;
            room.timeline.is_playing = false;
            room.timeline.waiting_barrier = false;
            room.timeline.anchor_media_ms = media_ms.max(0.0);
            room.timeline.anchor_server_ms = now;
            room.record_timeline_event();
            let tl = room.timeline.clone();
            room.broadcast(ServerMessage::TimelineUpdate {
                timeline: tl,
                reason: format!("pause por {}", peer_name),
                server_now_ms: now,
            });
        }

        ClientMessage::RequestSeek {
            media_ms,
            resume_playing,
        } => {
            let mut room = room_arc.write().await;
            if !can_control(role, &room) {
                let _ = tx.send(ServerMessage::Error {
                    message: "Apenas o Host pode avançar/voltar o tempo.".into(),
                });
                return;
            }
            let pos = media_ms.max(0.0);
            if resume_playing {
                let rate = room.timeline.playback_rate;
                initiate_play_or_barrier(state, room_arc, &mut room, pos, rate, "seek");
            } else {
                let now = state.server_now_ms();
                room.timeline.seq += 1;
                room.timeline.is_playing = false;
                room.timeline.waiting_barrier = false;
                room.timeline.anchor_media_ms = pos;
                room.timeline.anchor_server_ms = now;
                room.record_timeline_event();
                let tl = room.timeline.clone();
                room.broadcast(ServerMessage::TimelineUpdate {
                    timeline: tl,
                    reason: format!("seek por {}", peer_name),
                    server_now_ms: now,
                });
            }
        }

        ClientMessage::RequestRate { playback_rate } => {
            let mut room = room_arc.write().await;
            if !can_control(role, &room) {
                return;
            }
            let now = state.server_now_ms();
            let current_pos = room.timeline.expected_media_ms(now);
            let clamped = playback_rate.clamp(0.5, 2.0);
            room.timeline.seq += 1;
            room.timeline.anchor_media_ms = current_pos;
            room.timeline.anchor_server_ms = now;
            room.timeline.playback_rate = clamped;
            room.record_timeline_event();
            let tl = room.timeline.clone();
            room.broadcast(ServerMessage::TimelineUpdate {
                timeline: tl,
                reason: format!("velocidade {:.2}x", clamped),
                server_now_ms: now,
            });
        }

        ClientMessage::PeerReady {
            seq,
            buffered_ahead_ms,
        } => {
            let mut room = room_arc.write().await;
            if let Some(p) = room.peers.get_mut(peer_id) {
                p.telemetry.ready_seq = p.telemetry.ready_seq.max(seq);
                p.telemetry.buffered_ahead_ms = buffered_ahead_ms;
            }
            let now = state.server_now_ms();
            let peers = room.peer_list();
            room.broadcast(ServerMessage::PeersUpdated {
                peers,
                server_now_ms: now,
            });
            if room.timeline.waiting_barrier
                && room.timeline.seq == seq
                && room.all_peers_ready_for(seq)
            {
                release_barrier(&mut room, now, "all_ready");
            }
        }

        ClientMessage::ForceReleaseBarrier => {
            let mut room = room_arc.write().await;
            if !can_control(role, &room) {
                let _ = tx.send(ServerMessage::Error {
                    message: "Apenas o Host pode forçar o início antes do pré-buffer completar.".into(),
                });
                return;
            }
            if room.timeline.waiting_barrier {
                release_barrier(&mut room, state.server_now_ms(), "host_override");
            }
        }

        ClientMessage::PeerBuffering { media_ms } => {
            let mut room = room_arc.write().await;
            if let Some(p) = room.peers.get_mut(peer_id) {
                p.telemetry.status = SyncStatus::Buffering;
            }
            if room.mode != RoomMode::Streamer
                && room.settings.auto_pause_on_buffer
                && room.timeline.is_playing
                && !room.timeline.waiting_barrier
                && room.peers.len() >= 2
            {
                let rate = room.timeline.playback_rate;
                let pos = media_ms.max(0.0);
                initiate_play_or_barrier(
                    state,
                    room_arc,
                    &mut room,
                    pos,
                    rate,
                    &format!("rebuffer ({})", peer_name),
                );
            }
        }

        ClientMessage::Telemetry {
            rtt_ms,
            jitter_ms,
            clock_uncertainty_ms,
            drift_ms,
            playback_rate,
            personal_offset_ms,
            audio_output_latency_ms,
            buffered_ahead_ms,
            download_progress_pct,
            fully_cached,
            status,
            local_file_matched,
        } => {
            let mut room = room_arc.write().await;
            if let Some(p) = room.peers.get_mut(peer_id) {
                p.telemetry.rtt_ms = rtt_ms;
                p.telemetry.jitter_ms = jitter_ms;
                p.telemetry.clock_uncertainty_ms = clock_uncertainty_ms;
                p.telemetry.drift_ms = drift_ms;
                p.telemetry.playback_rate = playback_rate;
                p.telemetry.personal_offset_ms = personal_offset_ms;
                p.telemetry.audio_output_latency_ms = audio_output_latency_ms;
                p.telemetry.buffered_ahead_ms = buffered_ahead_ms;
                p.telemetry.download_progress_pct = download_progress_pct;
                p.telemetry.fully_cached = fully_cached;
                p.telemetry.status = status;
                p.telemetry.local_file_matched = local_file_matched;
            }
            let now = state.server_now_ms();
            let should_broadcast_peers =
                room.mode != RoomMode::Streamer || room.peers.len() <= 8 || (now - room.last_peers_broadcast_ms) >= 1500.0;
            if should_broadcast_peers {
                room.last_peers_broadcast_ms = now;
                let peers = room.peer_list();
                room.broadcast(ServerMessage::PeersUpdated {
                    peers,
                    server_now_ms: now,
                });
            }
        }

        ClientMessage::UpdateSettings { settings } => {
            if role != PeerRole::Host {
                let _ = tx.send(ServerMessage::Error {
                    message: "Somente o Host pode alterar as configurações da sala.".into(),
                });
                return;
            }
            let mut room = room_arc.write().await;
            room.settings = settings.clone();
            room.broadcast(ServerMessage::SettingsUpdated { settings });
        }

        ClientMessage::SetSyncPulse {
            active,
            interval_ms,
            tone_hz,
            total_beats,
        } => {
            let mut room = room_arc.write().await;
            if !can_control(role, &room) {
                let _ = tx.send(ServerMessage::Error {
                    message: "Apenas o Host pode iniciar/parar o Pulso de Calibração.".into(),
                });
                return;
            }
            let now = state.server_now_ms();
            if active {
                let lead = (room.max_peer_rtt() * 1.5 + 450.0).clamp(500.0, 1500.0);
                let pulse = SyncPulseState {
                    active: true,
                    epoch_server_ms: now + lead,
                    interval_ms: interval_ms.unwrap_or(2000.0).clamp(800.0, 5000.0),
                    tone_hz: tone_hz.unwrap_or(1000.0).clamp(220.0, 2400.0),
                    total_beats: total_beats.unwrap_or(20).clamp(4, 120),
                };
                room.acoustic_reports.clear();
                room.pulse = Some(pulse.clone());
                room.broadcast(ServerMessage::SyncPulseUpdated {
                    pulse: Some(pulse),
                    server_now_ms: now,
                });
            } else {
                room.pulse = None;
                room.broadcast(ServerMessage::SyncPulseUpdated {
                    pulse: None,
                    server_now_ms: now,
                });
            }
        }

        ClientMessage::ReportAcousticPulse {
            beat_index,
            offset_ms,
            peak_level,
        } => {
            let mut room = room_arc.write().await;
            let report = AcousticPulseReport {
                peer_id: peer_id.to_string(),
                peer_name: peer_name.to_string(),
                beat_index,
                offset_ms,
                peak_level,
            };
            if room.acoustic_reports.len() >= 100 {
                room.acoustic_reports.remove(0);
            }
            room.acoustic_reports.push(report.clone());
            room.broadcast(ServerMessage::AcousticPulseBroadcast { report });
        }

        ClientMessage::StartReactionTest { total_rounds } => {
            let mut room = room_arc.write().await;
            if !can_control(role, &room) {
                let _ = tx.send(ServerMessage::Error {
                    message: "Apenas o Host pode iniciar o Teste de Reação.".into(),
                });
                return;
            }
            let now = state.server_now_ms();
            let test_id = room.next_test_id;
            room.next_test_id += 1;
            let delay_ms = rand::thread_rng().gen_range(1800.0..3800.0);
            let test = ReactionTestState {
                test_id,
                active: true,
                round: 1,
                total_rounds: total_rounds.clamp(1, 10),
                stimulus_server_ms: now + delay_ms,
                submissions: Vec::new(),
            };
            room.reaction_test = Some(test.clone());
            room.broadcast(ServerMessage::ReactionTestUpdated {
                test: Some(test),
                server_now_ms: now,
            });
        }

        ClientMessage::NextReactionRound => {
            let mut room = room_arc.write().await;
            if !can_control(role, &room) {
                return;
            }
            let now = state.server_now_ms();
            if let Some(ref mut test) = room.reaction_test {
                if test.round < test.total_rounds {
                    test.round += 1;
                    let delay_ms = rand::thread_rng().gen_range(1600.0..3600.0);
                    test.stimulus_server_ms = now + delay_ms;
                    test.active = true;
                } else {
                    test.active = false;
                }
                let updated = test.clone();
                room.broadcast(ServerMessage::ReactionTestUpdated {
                    test: Some(updated),
                    server_now_ms: now,
                });
            }
        }

        ClientMessage::StopReactionTest => {
            let mut room = room_arc.write().await;
            if !can_control(role, &room) {
                return;
            }
            let now = state.server_now_ms();
            if let Some(ref mut test) = room.reaction_test {
                test.active = false;
                let updated = test.clone();
                room.broadcast(ServerMessage::ReactionTestUpdated {
                    test: Some(updated),
                    server_now_ms: now,
                });
            }
        }

        ClientMessage::SubmitReaction {
            test_id,
            round,
            pressed_server_ms,
            personal_offset_ms,
            clock_uncertainty_ms,
            source,
        } => {
            let mut room = room_arc.write().await;
            let now = state.server_now_ms();
            let mut should_broadcast = false;
            if let Some(ref mut test) = room.reaction_test {
                if test.test_id == test_id && test.round == round {
                    let already = test
                        .submissions
                        .iter()
                        .any(|s| s.peer_id == peer_id && s.round == round);
                    if !already {
                        let reaction_ms = pressed_server_ms - test.stimulus_server_ms;
                        test.submissions.push(ReactionSubmission {
                            peer_id: peer_id.to_string(),
                            peer_name: peer_name.to_string(),
                            round,
                            reaction_ms,
                            pressed_server_ms,
                            personal_offset_ms,
                            clock_uncertainty_ms,
                            source,
                        });
                        should_broadcast = true;
                    }
                }
            }
            if should_broadcast {
                let updated = room.reaction_test.clone();
                room.broadcast(ServerMessage::ReactionTestUpdated {
                    test: updated,
                    server_now_ms: now,
                });
            }
        }

        ClientMessage::StartStressTest => {
            if role != PeerRole::Host {
                let _ = tx.send(ServerMessage::Error {
                    message: "Apenas o Host pode executar o Teste Automatizado de Estresse.".into(),
                });
                return;
            }
            spawn_stress_test(state.clone(), room_arc.clone()).await;
        }

        ClientMessage::SendChat { text, media_ms } => {
            let clean = text.trim();
            if clean.is_empty() {
                return;
            }
            let mut room = room_arc.write().await;
            let id = room.next_chat_id;
            room.next_chat_id += 1;
            let msg = ChatMessage {
                id,
                peer_id: peer_id.to_string(),
                sender: peer_name.to_string(),
                text: clean.chars().take(400).collect(),
                server_ms: state.server_now_ms(),
                media_ms,
            };
            if room.chat.len() >= 100 {
                room.chat.remove(0);
            }
            room.chat.push(msg.clone());
            room.broadcast(ServerMessage::ChatBroadcast { message: msg });
        }

        ClientMessage::SetLocalSyncMedia {
            title,
            file_name,
            file_size,
            fingerprint,
            duration_ms,
            inspection,
        } => {
            let mut room = room_arc.write().await;
            let is_provider = room.media_provider_peer_id.as_deref() == Some(peer_id);
            if role != PeerRole::Host && !is_provider {
                return;
            }
            let descriptor = MediaDescriptor {
                title,
                file_name,
                file_size,
                fingerprint,
                mode: MediaSourceMode::LocalFileSync,
                stream_url: None,
                compat_stream_url: None,
                hls_url: None,
                external_id: None,
                source_url: None,
                duration_ms,
                inspection,
                audio_tracks: Vec::new(),
                active_audio_track: 0,
                video_remux_safe: false,
                subtitles: Vec::new(),
                ffmpeg_available: state.ffmpeg_available,
            };
            room.media_file_path = None;
            room.remote_media = None;
            room.subtitle_offset_ms = 0.0;
            room.media = Some(descriptor.clone());
            room.reset_all_user_ready();
            let now_ms = state.server_now_ms();
            room.timeline = PlaybackTimeline {
                seq: room.timeline.seq + 1,
                is_playing: false,
                anchor_media_ms: 0.0,
                anchor_server_ms: now_ms,
                playback_rate: 1.0,
                waiting_barrier: false,
            };
            room.timeline_history.clear();
            room.record_timeline_event();
            let tl = room.timeline.clone();
            room.broadcast(ServerMessage::MediaUpdated {
                media: Some(descriptor),
                timeline: tl,
            });
            let peers = room.peer_list();
            room.broadcast(ServerMessage::PeersUpdated {
                peers,
                server_now_ms: now_ms,
            });
        }

        ClientMessage::SetCalibrationMedia => {
            if role != PeerRole::Host {
                return;
            }
            let mut room = room_arc.write().await;
            let descriptor = MediaDescriptor {
                title: "Padrão de Calibração Audiovisual (60fps + Bip 1kHz)".into(),
                file_name: "calibration_pattern.wasm".into(),
                file_size: 0,
                fingerprint: "calibration-v1".into(),
                mode: MediaSourceMode::CalibrationPattern,
                stream_url: None,
                compat_stream_url: None,
                hls_url: None,
                external_id: None,
                source_url: None,
                duration_ms: Some(600_000.0),
                inspection: MediaInspection {
                    container: "Gerador Determinístico Rust/WASM".into(),
                    mime_type: "application/wasm".into(),
                    video_codecs: vec!["Canvas 60fps Timecode".into()],
                    audio_codecs: vec!["WebAudio 1kHz Sample-Accurate".into()],
                    subtitle_tracks: vec![],
                    chrome_native_likely: true,
                    firefox_native_likely: true,
                    needs_audio_transcode: false,
                    notes: vec!["Ideal para validar sincronia de frame e áudio em chamada antes do filme.".into()],
                },
                audio_tracks: Vec::new(),
                active_audio_track: 0,
                video_remux_safe: false,
                subtitles: Vec::new(),
                ffmpeg_available: state.ffmpeg_available,
            };
            room.media_file_path = None;
            room.remote_media = None;
            room.subtitle_offset_ms = 0.0;
            room.media = Some(descriptor.clone());
            room.reset_all_user_ready();
            let now_ms = state.server_now_ms();
            room.timeline = PlaybackTimeline {
                seq: room.timeline.seq + 1,
                is_playing: false,
                anchor_media_ms: 0.0,
                anchor_server_ms: now_ms,
                playback_rate: 1.0,
                waiting_barrier: false,
            };
            room.timeline_history.clear();
            room.record_timeline_event();
            let tl = room.timeline.clone();
            room.broadcast(ServerMessage::MediaUpdated {
                media: Some(descriptor),
                timeline: tl,
            });
            let peers = room.peer_list();
            room.broadcast(ServerMessage::PeersUpdated {
                peers,
                server_now_ms: now_ms,
            });
        }

        ClientMessage::SelectAudioTrack { audio_track_index } => {
            if role != PeerRole::Host {
                let _ = tx.send(ServerMessage::Error {
                    message: "Somente o Host pode trocar o canal de áudio da sala.".into(),
                });
                return;
            }
            if !state.ffmpeg_available {
                let _ = tx.send(ServerMessage::Error {
                    message: "FFmpeg portátil necessário para alternar faixas de áudio.".into(),
                });
                return;
            }
            let mut room = room_arc.write().await;
            let room_key = room.id.clone();
            let now = state.server_now_ms();
            let cur_pos = room.timeline.expected_media_ms(now);
            let was_playing = room.timeline.is_playing;

            let updated_media = match room.media.as_mut() {
                Some(m) => {
                    if audio_track_index >= m.audio_tracks.len() {
                        let _ = tx.send(ServerMessage::Error {
                            message: "Canal de áudio selecionado não existe neste arquivo.".into(),
                        });
                        return;
                    }
                    let fp8 = &m.fingerprint[..m.fingerprint.len().min(8)];
                    m.active_audio_track = audio_track_index;
                    m.hls_url = Some(format!(
                        "/api/rooms/{}/hls/a{}/index.m3u8?v={}",
                        room_key, audio_track_index, fp8
                    ));
                    m.compat_stream_url = Some(format!(
                        "/api/rooms/{}/stream-compat?v={}&audio={}",
                        room_key, fp8, audio_track_index
                    ));
                    m.clone()
                }
                None => return,
            };

            room.timeline.seq += 1;
            let seq = room.timeline.seq;
            room.timeline.anchor_media_ms = cur_pos;
            room.timeline.anchor_server_ms = now;
            let use_barrier = was_playing && room.mode != RoomMode::Streamer;
            room.timeline.waiting_barrier = use_barrier;
            room.timeline.is_playing = was_playing;
            if !use_barrier {
                room.record_timeline_event();
            }

            let tl = room.timeline.clone();
            room.broadcast(ServerMessage::AudioTrackUpdated {
                media: updated_media,
                timeline: tl,
            });

            if use_barrier {
                let timeout_ms = room.settings.barrier_timeout_ms.clamp(8_000, 60_000);
                let room_clone = room_arc.clone();
                let state_clone = state.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
                    let mut r = room_clone.write().await;
                    if r.timeline.waiting_barrier && r.timeline.seq == seq {
                        release_barrier(&mut r, state_clone.server_now_ms(), "audio_switch_timeout");
                    }
                });
            }
        }

        ClientMessage::SetSubtitleOffset { offset_ms } => {
            if role != PeerRole::Host {
                let _ = tx.send(ServerMessage::Error {
                    message: "Somente o Host pode ajustar a sincronia das legendas da sala.".into(),
                });
                return;
            }
            if !offset_ms.is_finite() {
                return;
            }
            let clamped = offset_ms.clamp(-60_000.0, 60_000.0);
            let mut room = room_arc.write().await;
            room.subtitle_offset_ms = clamped;
            room.broadcast(ServerMessage::SubtitleOffsetUpdated { offset_ms: clamped });
        }

        ClientMessage::TriggerLiveMarker => {
            if role != PeerRole::Host {
                let _ = tx.send(ServerMessage::Error {
                    message: "Somente o Streamer (Host) pode disparar o sinal de sincronia da live.".into(),
                });
                return;
            }
            let mut room = room_arc.write().await;
            let now = state.server_now_ms();
            let id = room.next_marker_id;
            room.next_marker_id += 1;
            // Preserve previous consensus delay until first viewer clicks the new marker
            let prev_consensus = room.live_marker.as_ref().and_then(|m| m.consensus_delay_ms);
            room.live_delay_samples.clear();
            let marker = LiveMarkerState {
                marker_id: id,
                triggered_server_ms: now,
                sample_count: 0,
                consensus_delay_ms: prev_consensus,
            };
            room.live_marker = Some(marker.clone());
            room.broadcast(ServerMessage::LiveMarkerUpdated {
                marker: Some(marker),
            });
        }

        ClientMessage::ReportLiveDelay {
            marker_id,
            delay_ms,
        } => {
            if !delay_ms.is_finite() {
                return;
            }
            let mut room = room_arc.write().await;
            let valid_marker = room
                .live_marker
                .as_ref()
                .map(|m| m.marker_id == marker_id)
                .unwrap_or(false);
            if !valid_marker {
                return;
            }
            let clamped = delay_ms.clamp(0.0, 600_000.0);
            room.live_delay_samples.insert(peer_id.to_string(), clamped);
            let samples: Vec<f64> = room.live_delay_samples.values().copied().collect();
            let consensus = compute_median_delay_ms(&samples);
            let count = samples.len();
            if let Some(ref mut marker) = room.live_marker {
                marker.sample_count = count;
                marker.consensus_delay_ms = consensus;
                let updated = marker.clone();
                room.broadcast(ServerMessage::LiveMarkerUpdated {
                    marker: Some(updated),
                });
            }
        }

        ClientMessage::SetManualGroupDelay { delay_ms } => {
            if role != PeerRole::Host {
                let _ = tx.send(ServerMessage::Error {
                    message: "Somente o Streamer (Host) pode definir o delay do grupo.".into(),
                });
                return;
            }
            if !delay_ms.is_finite() {
                return;
            }
            let mut room = room_arc.write().await;
            let clamped = delay_ms.clamp(0.0, 600_000.0);
            let now = state.server_now_ms();
            let id = room.next_marker_id;
            room.next_marker_id += 1;
            room.live_delay_samples.clear();
            let marker = LiveMarkerState {
                marker_id: id,
                triggered_server_ms: now,
                sample_count: 1,
                consensus_delay_ms: Some(clamped),
            };
            room.live_marker = Some(marker.clone());
            room.broadcast(ServerMessage::LiveMarkerUpdated {
                marker: Some(marker),
            });
        }

        ClientMessage::SetMediaProvider { target_peer_id } => {
            if role != PeerRole::Host {
                let _ = tx.send(ServerMessage::Error {
                    message: "Somente o Host pode autorizar outra pessoa a streamar/enviar o vídeo.".into(),
                });
                return;
            }
            let mut room = room_arc.write().await;
            let now = state.server_now_ms();
            match target_peer_id {
                Some(ref pid) if !pid.is_empty() => {
                    let Some(target) = room.peers.get(pid) else {
                        let _ = tx.send(ServerMessage::Error {
                            message: "Participante não encontrado na sala.".into(),
                        });
                        return;
                    };
                    if target.telemetry.role == PeerRole::Host {
                        let _ = tx.send(ServerMessage::Error {
                            message: "O Host já possui permissão para carregar mídia.".into(),
                        });
                        return;
                    }
                    let target_name = target.telemetry.name.clone();
                    let provider_token = room.media_provider_token.clone();
                    room.media_provider_peer_id = Some(pid.clone());

                    // Deliver secret provider_token ONLY to the delegated participant; others get None!
                    for (id, peer) in &room.peers {
                        let tok = if id == pid {
                            Some(provider_token.clone())
                        } else {
                            None
                        };
                        let _ = peer.tx.send(ServerMessage::MediaProviderUpdated {
                            peer_id: Some(pid.clone()),
                            peer_name: Some(target_name.clone()),
                            provider_token: tok,
                        });
                    }
                }
                _ => {
                    room.media_provider_peer_id = None;
                    room.broadcast(ServerMessage::MediaProviderUpdated {
                        peer_id: None,
                        peer_name: None,
                        provider_token: None,
                    });
                }
            }
            let peers = room.peer_list();
            room.broadcast(ServerMessage::PeersUpdated {
                peers,
                server_now_ms: now,
            });
        }

        ClientMessage::SetUserReady { ready } => {
            let mut room = room_arc.write().await;
            let now = state.server_now_ms();
            if let Some(peer) = room.peers.get_mut(peer_id) {
                peer.telemetry.user_ready = ready;
            }
            let peers = room.peer_list();
            room.broadcast(ServerMessage::PeersUpdated {
                peers,
                server_now_ms: now,
            });
        }

        ClientMessage::Join { .. } | ClientMessage::ClockPing { .. } => {}
    }
}

fn initiate_play_or_barrier(
    state: &AppState,
    room_arc: &Arc<RwLock<Room>>,
    room: &mut Room,
    media_ms: f64,
    playback_rate: f64,
    reason: &str,
) {
    let now = state.server_now_ms();
    room.timeline.seq += 1;
    let seq = room.timeline.seq;
    room.timeline.anchor_media_ms = media_ms;
    room.timeline.playback_rate = playback_rate;

    let is_streaming = room
        .media
        .as_ref()
        .map(|m| {
            matches!(
                m.mode,
                MediaSourceMode::HostStream
                    | MediaSourceMode::HostFfmpegCompat
                    | MediaSourceMode::RemoteProxy
            )
        })
        .unwrap_or(false);
    let min_buf = room.settings.min_buffer_secs;

    // Streamer mode NEVER blocks the Streamer on viewer buffering; solo also starts immediately!
    if room.mode == RoomMode::Streamer || (room.peers.len() <= 1 && (!is_streaming || min_buf <= 0.1)) {
        room.timeline.is_playing = true;
        room.timeline.waiting_barrier = false;
        room.timeline.anchor_server_ms = now + 80.0;
        room.record_timeline_event();
        let tl = room.timeline.clone();
        room.broadcast(ServerMessage::TimelineUpdate {
            timeline: tl,
            reason: format!("{} (início imediato)", reason),
            server_now_ms: now,
        });
        return;
    }

    // Pre-buffer barrier: waits until ALL peers have buffered `min_buffer_secs` (default 15s)
    // before scheduling a simultaneous future start timestamp!
    room.timeline.is_playing = true;
    room.timeline.waiting_barrier = true;
    room.timeline.anchor_server_ms = now;
    let tl = room.timeline.clone();
    room.broadcast(ServerMessage::TimelineUpdate {
        timeline: tl,
        reason: if is_streaming && min_buf > 0.1 {
            format!("{} (pré-carregando {:.0}s de buffer em todos)", reason, min_buf)
        } else {
            format!("{} (aguardando sincronização dos peers)", reason)
        },
        server_now_ms: now,
    });

    let timeout_ms = if is_streaming && min_buf > 0.1 {
        room.settings.barrier_timeout_ms.clamp(5_000, 90_000)
    } else {
        room.settings.barrier_timeout_ms.clamp(1_000, 10_000)
    };
    let room_clone = room_arc.clone();
    let state_clone = state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
        let mut r = room_clone.write().await;
        if r.timeline.waiting_barrier && r.timeline.seq == seq {
            release_barrier(&mut r, state_clone.server_now_ms(), "barrier_timeout");
        }
    });
}

fn release_barrier(room: &mut Room, now_ms: f64, why: &str) {
    // Lead time guarantees every client receives the start command BEFORE anchor_server_ms arrives
    let lead_ms = (room.max_peer_rtt() * 1.6 + 140.0).clamp(180.0, 1200.0);
    room.timeline.waiting_barrier = false;
    room.timeline.is_playing = true;
    room.timeline.anchor_server_ms = now_ms + lead_ms;
    room.record_timeline_event();
    let tl = room.timeline.clone();
    room.broadcast(ServerMessage::TimelineUpdate {
        timeline: tl,
        reason: format!("start_sync ({}, lead {:.0}ms)", why, lead_ms),
        server_now_ms: now_ms,
    });
}

async fn spawn_stress_test(state: AppState, room_arc: Arc<RwLock<Room>>) {
    let test_id = {
        let mut r = room_arc.write().await;
        let id = r.next_test_id;
        r.next_test_id += 1;
        let report = StressTestReport {
            test_id: id,
            phase: "Fase 1/3: Verificando relógio NTP e iniciando playback sincronizado...".into(),
            completed: false,
            passed: false,
            max_clock_uncertainty_ms: 0.0,
            max_peer_drift_ms: 0.0,
            max_inter_peer_spread_ms: 0.0,
            notes: vec!["Teste automatizado iniciado pelo Host.".into()],
        };
        r.stress_report = Some(report.clone());
        r.broadcast(ServerMessage::StressTestUpdated { report });
        id
    };

    tokio::spawn(async move {
        // Ensure playback is running for drift recovery verification
        {
            let mut r = room_arc.write().await;
            let now = state.server_now_ms();
            let pos = if r.timeline.is_playing {
                r.timeline.expected_media_ms(now)
            } else {
                r.timeline.anchor_media_ms
            };
            initiate_play_or_barrier(&state, &room_arc, &mut r, pos, 1.0, "stress_test_start");
        }

        tokio::time::sleep(Duration::from_millis(1200)).await;

        // Phase 2: Inject synthetic +110ms drift onto all clients to prove PLL micro-warp recovery!
        {
            let mut r = room_arc.write().await;
            let report = StressTestReport {
                test_id,
                phase: "Fase 2/3: Injetando +110ms de desvio sintético para testar recuperação PLL...".into(),
                completed: false,
                passed: false,
                max_clock_uncertainty_ms: 0.0,
                max_peer_drift_ms: 0.0,
                max_inter_peer_spread_ms: 0.0,
                notes: vec!["Motor PLL WASM corrigindo desvio suavemente sem travar áudio...".into()],
            };
            r.stress_report = Some(report.clone());
            r.broadcast(ServerMessage::StressTestUpdated { report });
            r.broadcast(ServerMessage::StressTestCommand {
                test_id,
                action: "inject_drift".into(),
                inject_drift_ms: Some(110.0),
            });
        }

        // Wait 4.2s for 3-zone PLL micro-warp (~3-4% speed delta) to pull 110ms back under ±20ms
        tokio::time::sleep(Duration::from_millis(4200)).await;

        // Phase 3: Evaluate telemetry across all connected peers
        let mut r = room_arc.write().await;
        let peers = r.peer_list();
        let mut max_unc = 0.0_f64;
        let mut max_drift = 0.0_f64;
        let mut min_signed = f64::INFINITY;
        let mut max_signed = f64::NEG_INFINITY;
        let mut notes = Vec::new();

        for p in &peers {
            max_unc = max_unc.max(p.clock_uncertainty_ms);
            max_drift = max_drift.max(p.drift_ms.abs());
            min_signed = min_signed.min(p.drift_ms);
            max_signed = max_signed.max(p.drift_ms);
            notes.push(format!(
                "{}: RTT {:.1}ms | Relógio ±{:.1}ms | Drift {:+.1}ms | Status {:?}",
                p.name, p.rtt_ms, p.clock_uncertainty_ms, p.drift_ms, p.status
            ));
        }

        let spread = if peers.len() >= 2 {
            (max_signed - min_signed).abs()
        } else {
            max_drift
        };

        let passed = !peers.is_empty() && max_unc <= 30.0 && max_drift <= 35.0 && spread <= 40.0;
        if passed {
            notes.push(
                "APROVADO: Todos os participantes convergiram em sub-frame (<35ms) após injeção de desvio!".into(),
            );
        } else {
            warn!(
                "Stress test failed: unc={:.1}, drift={:.1}, spread={:.1}",
                max_unc, max_drift, spread
            );
            notes.push(
                "ATENÇÃO: Drift ou incerteza acima do alvo (35ms). Verifique se o vídeo está carregado/tocando em todas as abas.".into(),
            );
        }

        let final_report = StressTestReport {
            test_id,
            phase: if passed {
                "Concluído — PASSOU!".into()
            } else {
                "Concluído — Atenção necessária".into()
            },
            completed: true,
            passed,
            max_clock_uncertainty_ms: max_unc,
            max_peer_drift_ms: max_drift,
            max_inter_peer_spread_ms: spread,
            notes,
        };
        r.stress_report = Some(final_report.clone());
        r.broadcast(ServerMessage::StressTestUpdated {
            report: final_report,
        });
    });
}
