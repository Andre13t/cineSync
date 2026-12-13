use futures_util::{SinkExt, StreamExt};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use sync_core::{
    analyze_reaction_submissions, ClientMessage, ClockSyncEngine, MediaDescriptor, PeerRole,
    ServerMessage,
};
use sync_server::state::AppState;
use sync_server::{build_router, CreateRoomResponse, RoomInfoResponse};
use tokio::net::TcpListener;
use tokio_tungstenite::tungstenite::Message;

async fn spawn_test_server() -> SocketAddr {
    spawn_test_server_opts(false).await
}

async fn spawn_test_server_opts(ffmpeg_available: bool) -> SocketAddr {
    sync_server::remote_media::ensure_tls_provider();
    let state = AppState::new(
        0,
        vec!["127.0.0.1".into()],
        None,
        std::env::temp_dir(),
        ffmpeg_available,
    );
    let app = build_router(state, None);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await
        .unwrap();
    });
    addr
}

type WsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn ws_connect(addr: SocketAddr) -> WsStream {
    let url = format!("ws://{}/ws", addr);
    let (stream, _) = tokio_tungstenite::connect_async(&url).await.unwrap();
    stream
}

async fn ws_send(ws: &mut WsStream, msg: &ClientMessage) {
    let json = serde_json::to_string(msg).unwrap();
    ws.send(Message::Text(json.into())).await.unwrap();
}

async fn ws_recv_server(ws: &mut WsStream) -> ServerMessage {
    let deadline = tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(Ok(frame)) = ws.next().await {
            if let Message::Text(t) = frame {
                if let Ok(m) = serde_json::from_str::<ServerMessage>(&t) {
                    return m;
                }
            }
        }
        panic!("WebSocket closed unexpectedly");
    })
    .await
    .expect("Timed out waiting for ServerMessage");
    deadline
}

/// Perform `rounds` NTP pings with simulated one-way latency & local clock skew!
async fn run_simulated_clock_sync(
    ws: &mut WsStream,
    clock: &mut ClockSyncEngine,
    base_instant: Instant,
    clock_skew_ms: f64,
    one_way_delay_ms: u64,
    rounds: u64,
) {
    for seq in 1..=rounds {
        let t0 = base_instant.elapsed().as_secs_f64() * 1000.0 + clock_skew_ms;
        if one_way_delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(one_way_delay_ms)).await;
        }
        ws_send(
            ws,
            &ClientMessage::ClockPing {
                seq,
                t0_client_ms: t0,
            },
        )
        .await;

        let pong = loop {
            let m = ws_recv_server(ws).await;
            if let ServerMessage::ClockPong {
                seq: rseq,
                t0_client_ms,
                t1_server_ms,
                t2_server_ms,
            } = m
            {
                if rseq == seq {
                    break (t0_client_ms, t1_server_ms, t2_server_ms);
                }
            }
        };

        if one_way_delay_ms > 0 {
            tokio::time::sleep(Duration::from_millis(one_way_delay_ms)).await;
        }
        let t3 = base_instant.elapsed().as_secs_f64() * 1000.0 + clock_skew_ms;
        clock.record_pong(pong.0, pong.1, pong.2, t3);
    }
}

#[tokio::test]
async fn multi_client_clock_sync_barrier_play_and_reaction_calibration() {
    let addr = spawn_test_server().await;
    let http = reqwest::Client::new();

    // 1. Create a password-protected room via HTTP API
    let created: CreateRoomResponse = http
        .post(format!("http://{}/api/rooms", addr))
        .json(&serde_json::json!({
            "room_name": "Sessão Teste Sync",
            "password": "pipoca"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // 2. Verify public room preview endpoint (used when opening invite link)
    let preview: RoomInfoResponse = http
        .get(format!("http://{}/api/rooms/{}", addr, created.room_id))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(preview.room_name, "Sessão Teste Sync");
    assert!(preview.has_password);

    // 3. Connect Host (bypasses password using host_token)
    let mut host_ws = ws_connect(addr).await;
    ws_send(
        &mut host_ws,
        &ClientMessage::Join {
            room_id: created.room_id.clone(),
            name: "Host".into(),
            host_token: Some(created.host_token.clone()),
            password: None,
        },
    )
    .await;
    match ws_recv_server(&mut host_ws).await {
        ServerMessage::Joined { role, .. } => assert_eq!(role, PeerRole::Host),
        other => panic!("Expected Joined for host, got {:?}", other),
    }

    // 4. Guest tries wrong password -> rejected, then joins with right password
    let mut guest_ws = ws_connect(addr).await;
    ws_send(
        &mut guest_ws,
        &ClientMessage::Join {
            room_id: created.room_id.clone(),
            name: "AmigoBT".into(),
            host_token: None,
            password: Some("errada".into()),
        },
    )
    .await;
    assert!(matches!(
        ws_recv_server(&mut guest_ws).await,
        ServerMessage::Error { .. }
    ));

    ws_send(
        &mut guest_ws,
        &ClientMessage::Join {
            room_id: created.room_id.clone(),
            name: "AmigoBT".into(),
            host_token: None,
            password: Some("pipoca".into()),
        },
    )
    .await;
    match ws_recv_server(&mut guest_ws).await {
        ServerMessage::Joined { role, .. } => assert_eq!(role, PeerRole::Guest),
        other => panic!("Expected Joined for guest, got {:?}", other),
    }

    // 5. Simulate NTP Clock Sync with 30-second clock skew & 35ms one-way latency on Guest!
    let base = Instant::now();
    let mut host_clock = ClockSyncEngine::default();
    let mut guest_clock = ClockSyncEngine::default();

    run_simulated_clock_sync(&mut host_ws, &mut host_clock, base, 0.0, 2, 8).await;
    run_simulated_clock_sync(&mut guest_ws, &mut guest_clock, base, 30_000.0, 25, 8).await;

    assert!(host_clock.is_locked());
    assert!(guest_clock.is_locked());

    // At the exact same physical instant, both clients must agree on server_now within < 15ms!
    let phys_ms = base.elapsed().as_secs_f64() * 1000.0;
    let host_est_server = host_clock.client_to_server_ms(phys_ms);
    let guest_est_server = guest_clock.client_to_server_ms(phys_ms + 30_000.0);
    let clock_diff = (host_est_server - guest_est_server).abs();
    assert!(
        clock_diff < 15.0,
        "Host and Guest estimated server clocks differed by {:.2}ms (expected < 15ms)",
        clock_diff
    );

    // 6. Test Barrier-Synchronized Play (must wait for both peers before releasing!)
    ws_send(
        &mut host_ws,
        &ClientMessage::RequestPlay {
            media_ms: 42_000.0,
            playback_rate: Some(1.0),
        },
    )
    .await;

    let seq = loop {
        if let ServerMessage::TimelineUpdate { timeline, .. } = ws_recv_server(&mut host_ws).await {
            assert!(
                timeline.waiting_barrier,
                "With 2 peers, server must enter pre-buffer barrier first"
            );
            assert_eq!(timeline.anchor_media_ms, 42_000.0);
            break timeline.seq;
        }
    };

    // Both peers signal ready -> barrier releases with future scheduled anchor_server_ms!
    ws_send(
        &mut host_ws,
        &ClientMessage::PeerReady {
            seq,
            buffered_ahead_ms: 5_000.0,
        },
    )
    .await;
    ws_send(
        &mut guest_ws,
        &ClientMessage::PeerReady {
            seq,
            buffered_ahead_ms: 5_000.0,
        },
    )
    .await;

    let released_tl = loop {
        if let ServerMessage::TimelineUpdate {
            timeline,
            server_now_ms,
            ..
        } = ws_recv_server(&mut guest_ws).await
        {
            if !timeline.waiting_barrier && timeline.is_playing {
                assert!(
                    timeline.anchor_server_ms > server_now_ms + 100.0,
                    "Released barrier must schedule start in the future for simultaneous launch"
                );
                break timeline;
            }
        }
    };

    // Verify expected media position alignment between Host and Guest after launch
    let check_time_h = released_tl.anchor_server_ms + 1000.0;
    let check_time_g = check_time_h + (guest_est_server - host_est_server);
    let pos_diff =
        (released_tl.expected_media_ms(check_time_h) - released_tl.expected_media_ms(check_time_g))
            .abs();
    assert!(
        pos_diff < 15.0,
        "Expected simultaneous video position diff < 15ms, got {:.2}ms",
        pos_diff
    );

    // 7. Voice-Call Reaction Sync Test: detect Guest's simulated +160ms Bluetooth lag!
    ws_send(
        &mut host_ws,
        &ClientMessage::StartReactionTest { total_rounds: 2 },
    )
    .await;

    let (test_id, stim1) = loop {
        if let ServerMessage::ReactionTestUpdated {
            test: Some(t), ..
        } = ws_recv_server(&mut host_ws).await
        {
            if t.round == 1 {
                break (t.test_id, t.stimulus_server_ms);
            }
        }
    };

    // Round 1: Host reacts in 210ms, Guest (with Bluetooth lag) reacts in 370ms
    ws_send(
        &mut host_ws,
        &ClientMessage::SubmitReaction {
            test_id,
            round: 1,
            pressed_server_ms: stim1 + 210.0,
            personal_offset_ms: 0.0,
            clock_uncertainty_ms: host_clock.estimate().uncertainty_ms,
            source: "manual".into(),
        },
    )
    .await;
    ws_send(
        &mut guest_ws,
        &ClientMessage::SubmitReaction {
            test_id,
            round: 1,
            pressed_server_ms: stim1 + 370.0,
            personal_offset_ms: 0.0,
            clock_uncertainty_ms: guest_clock.estimate().uncertainty_ms,
            source: "manual".into(),
        },
    )
    .await;

    // Advance to Round 2
    ws_send(&mut host_ws, &ClientMessage::NextReactionRound).await;
    let stim2 = loop {
        if let ServerMessage::ReactionTestUpdated {
            test: Some(t), ..
        } = ws_recv_server(&mut host_ws).await
        {
            if t.round == 2 {
                break t.stimulus_server_ms;
            }
        }
    };

    ws_send(
        &mut host_ws,
        &ClientMessage::SubmitReaction {
            test_id,
            round: 2,
            pressed_server_ms: stim2 + 215.0,
            personal_offset_ms: 0.0,
            clock_uncertainty_ms: host_clock.estimate().uncertainty_ms,
            source: "manual".into(),
        },
    )
    .await;
    ws_send(
        &mut guest_ws,
        &ClientMessage::SubmitReaction {
            test_id,
            round: 2,
            pressed_server_ms: stim2 + 375.0,
            personal_offset_ms: 0.0,
            clock_uncertainty_ms: guest_clock.estimate().uncertainty_ms,
            source: "manual".into(),
        },
    )
    .await;

    let final_test = loop {
        if let ServerMessage::ReactionTestUpdated {
            test: Some(t), ..
        } = ws_recv_server(&mut host_ws).await
        {
            if t.submissions.len() == 4 {
                break t;
            }
        }
    };

    let analysis = analyze_reaction_submissions(&final_test.submissions);
    assert_eq!(analysis.verdict, "AJUSTE RECOMENDADO");
    assert!(analysis.inter_peer_spread_ms >= 150.0);
}

#[tokio::test]
async fn mkv_local_load_ebml_inspection_http_range_206_and_srt_to_vtt() {
    let addr = spawn_test_server().await;
    let http = reqwest::Client::new();

    // Create room
    let created: CreateRoomResponse = http
        .post(format!("http://{}/api/rooms", addr))
        .json(&serde_json::json!({ "room_name": "Sala MKV" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // Write a realistic synthetic .mkv file + matching sibling .srt subtitle
    let temp_dir = std::env::temp_dir().join(format!("cinesync_test_{}", created.room_id));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let mkv_path: PathBuf = temp_dir.join("anime_ep01.mkv");
    let srt_path: PathBuf = temp_dir.join("anime_ep01.pt-br.srt");

    let mut mkv_bytes = vec![0x1A, 0x45, 0xDF, 0xA3, 0x9F, 0x42, 0x82];
    mkv_bytes.extend_from_slice(b"matroska____V_MPEG4/ISO/AVC____A_OPUS____");
    for i in 0..4096u32 {
        mkv_bytes.push((i % 251) as u8);
    }
    std::fs::write(&mkv_path, &mkv_bytes).unwrap();
    std::fs::write(
        &srt_path,
        "1\r\n00:00:02,100 --> 00:00:05,400\r\nTeste de legenda sincronizada!\r\n",
    )
    .unwrap();

    // Host loads local MKV directly from disk (zero copy)
    let desc: MediaDescriptor = http
        .post(format!(
            "http://{}/api/rooms/{}/media/local-path",
            addr, created.room_id
        ))
        .json(&serde_json::json!({
            "host_token": created.host_token,
            "file_path": mkv_path.to_string_lossy()
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    assert!(desc.inspection.container.contains("Matroska"));
    assert!(desc.inspection.video_codecs.iter().any(|c| c.contains("H.264")));
    assert!(desc.inspection.audio_codecs.iter().any(|c| c.contains("Opus")));
    assert!(desc.inspection.chrome_native_likely);
    assert_eq!(desc.subtitles.len(), 1, "Sibling .srt must be auto-discovered");

    // Verify HTTP 206 Partial Content Range streaming
    let stream_url = format!("http://{}{}", addr, desc.stream_url.unwrap());
    let resp = http
        .get(&stream_url)
        .header("Range", "bytes=100-199")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 206);
    assert_eq!(
        resp.headers().get("content-type").unwrap().to_str().unwrap(),
        "video/x-matroska"
    );
    assert_eq!(
        resp.headers()
            .get("content-range")
            .unwrap()
            .to_str()
            .unwrap(),
        format!("bytes 100-199/{}", mkv_bytes.len())
    );
    let body = resp.bytes().await.unwrap();
    assert_eq!(body.len(), 100);
    assert_eq!(&body[..], &mkv_bytes[100..200]);

    // Verify auto-converted WebVTT subtitle endpoint
    let sub_url = format!("http://{}{}", addr, desc.subtitles[0].url);
    let vtt_resp = http.get(&sub_url).send().await.unwrap();
    assert_eq!(vtt_resp.status().as_u16(), 200);
    let vtt = vtt_resp.text().await.unwrap();
    assert!(vtt.starts_with("WEBVTT"));
    assert!(vtt.contains("00:00:02.100 --> 00:00:05.400"));
    assert!(vtt.contains("Teste de legenda sincronizada!"));

    // Verify open-ended Range: bytes=0- on a >4MiB file is capped to 4MiB to prevent bufferbloat
    let big_mkv_path = temp_dir.join("big_movie.mkv");
    let mut big_bytes = vec![0x1A, 0x45, 0xDF, 0xA3, 0x9F, 0x42, 0x82];
    big_bytes.extend_from_slice(b"matroska____V_MPEG4/ISO/AVC____A_AAC____");
    big_bytes.resize(5 * 1024 * 1024, 0xAB);
    std::fs::write(&big_mkv_path, &big_bytes).unwrap();

    let big_desc: MediaDescriptor = http
        .post(format!(
            "http://{}/api/rooms/{}/media/local-path",
            addr, created.room_id
        ))
        .json(&serde_json::json!({
            "host_token": created.host_token,
            "file_path": big_mkv_path.to_string_lossy()
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let big_stream_url = format!("http://{}{}", addr, big_desc.stream_url.unwrap());
    let capped_resp = http
        .get(&big_stream_url)
        .header("Range", "bytes=0-")
        .send()
        .await
        .unwrap();
    assert_eq!(capped_resp.status().as_u16(), 206);
    assert_eq!(
        capped_resp
            .headers()
            .get("content-range")
            .unwrap()
            .to_str()
            .unwrap(),
        format!("bytes 0-4194303/{}", 5 * 1024 * 1024)
    );
    let capped_body = capped_resp.bytes().await.unwrap();
    assert_eq!(capped_body.len(), 4 * 1024 * 1024);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn youtube_and_remote_proxy_links_work_with_2mb_range_cap() {
    let addr = spawn_test_server().await;
    let http = reqwest::Client::new();

    // Create room
    let created: CreateRoomResponse = http
        .post(format!("http://{}/api/rooms", addr))
        .json(&serde_json::json!({ "room_name": "Sala Links" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // 1. Load a YouTube link (with ?t=90 start offset)
    let yt_desc: MediaDescriptor = http
        .post(format!(
            "http://{}/api/rooms/{}/media/link",
            addr, created.room_id
        ))
        .json(&serde_json::json!({
            "host_token": created.host_token,
            "url": "https://youtu.be/dQw4w9WgXcQ?t=90"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    assert_eq!(yt_desc.mode, sync_core::MediaSourceMode::YouTube);
    assert_eq!(yt_desc.external_id.as_deref(), Some("dQw4w9WgXcQ"));

    // 2. Test RemoteProxy mode against a local mock remote HTTP file server (5 MiB synthetic .mkv)
    let temp_dir = std::env::temp_dir().join(format!("cinesync_remote_{}", created.room_id));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let mock_path = temp_dir.join("cloud_movie.mkv");
    let mut mock_bytes = vec![0x1A, 0x45, 0xDF, 0xA3, 0x9F, 0x42, 0x82];
    mock_bytes.extend_from_slice(b"matroska____V_MPEG4/ISO/AVC____A_OPUS____");
    mock_bytes.resize(5 * 1024 * 1024, 0x42);
    std::fs::write(&mock_path, &mock_bytes).unwrap();

    // Load into a second room as a raw source server so we can proxy its HTTP stream URL!
    let src_room: CreateRoomResponse = http
        .post(format!("http://{}/api/rooms", addr))
        .json(&serde_json::json!({ "room_name": "Mock Origin" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let src_desc: MediaDescriptor = http
        .post(format!(
            "http://{}/api/rooms/{}/media/local-path",
            addr, src_room.room_id
        ))
        .json(&serde_json::json!({
            "host_token": src_room.host_token,
            "file_path": mock_path.to_string_lossy()
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let remote_origin_url = format!("http://{}{}", addr, src_desc.stream_url.unwrap());

    // Now load that URL into our target room via `/media/link` (RemoteProxy!)
    let proxy_desc: MediaDescriptor = http
        .post(format!(
            "http://{}/api/rooms/{}/media/link",
            addr, created.room_id
        ))
        .json(&serde_json::json!({
            "host_token": created.host_token,
            "url": remote_origin_url
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    assert_eq!(proxy_desc.mode, sync_core::MediaSourceMode::RemoteProxy);
    assert!(proxy_desc.inspection.container.contains("Matroska"));
    assert!(proxy_desc.inspection.video_codecs.iter().any(|c| c.contains("H.264")));

    // Fetch via `/stream-remote` with open-ended Range: bytes=0- -> verify 206 capped to 4 MiB!
    let proxy_stream_url = format!("http://{}{}", addr, proxy_desc.stream_url.unwrap());
    let resp = http
        .get(&proxy_stream_url)
        .header("Range", "bytes=0-")
        .send()
        .await
        .unwrap();
    assert_eq!(resp.status().as_u16(), 206);
    let body = resp.bytes().await.unwrap();
    assert_eq!(body.len(), 4 * 1024 * 1024);
    assert_eq!(&body[..4], &[0x1A, 0x45, 0xDF, 0xA3]);

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn subtitle_offset_sync_tv_room_list_and_multi_audio_hls_work() {
    let has_ffmpeg = sync_server::network::detect_ffmpeg_available();
    let addr = spawn_test_server_opts(has_ffmpeg).await;
    let http = reqwest::Client::new();

    let created: CreateRoomResponse = http
        .post(format!("http://{}/api/rooms", addr))
        .json(&serde_json::json!({ "room_name": "Sala TV & Multi-Audio" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    // 1. Verify GET /api/rooms lists active room for Smart TV quick-join
    let rooms_list: Vec<serde_json::Value> = http
        .get(format!("http://{}/api/rooms", addr))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(
        rooms_list.iter().any(|r| r["room_id"] == created.room_id),
        "Active room should appear in /api/rooms for Smart TV quick join"
    );

    // 2. Connect Host & Guest over WS
    let ws_url = format!("ws://{}/ws", addr);
    let (mut host_ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    ws_send(
        &mut host_ws,
        &ClientMessage::Join {
            room_id: created.room_id.clone(),
            name: "Host".into(),
            host_token: Some(created.host_token.clone()),
            password: None,
        },
    )
    .await;
    let _ = ws_recv_server(&mut host_ws).await;

    let (mut guest_ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    ws_send(
        &mut guest_ws,
        &ClientMessage::Join {
            room_id: created.room_id.clone(),
            name: "Guest".into(),
            host_token: None,
            password: None,
        },
    )
    .await;
    let _ = ws_recv_server(&mut guest_ws).await;

    // 3. Create temp media + SRT subtitle (real 2-track MKV if ffmpeg is available, else synthetic MKV)
    let temp_dir = std::env::temp_dir().join(format!("cinesync_multi_{}", created.room_id));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let mkv_path = temp_dir.join("filme_dual.mkv");
    let srt_path = temp_dir.join("filme_dual.srt");
    std::fs::write(
        &srt_path,
        "1\r\n00:00:01,000 --> 00:00:03,000\r\nTeste de legenda sincronizada!\r\n",
    )
    .unwrap();

    let has_ffmpeg = sync_server::network::find_ffmpeg_binary().is_some();
    if let Some(ffmpeg) = sync_server::network::find_ffmpeg_binary() {
        let status = std::process::Command::new(ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=4:size=320x240:rate=24",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=4",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=880:duration=4",
                "-map",
                "0:v:0",
                "-map",
                "1:a:0",
                "-map",
                "2:a:0",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "aac",
                "-metadata:s:a:0",
                "language=por",
                "-metadata:s:a:0",
                "title=Dublado",
                "-metadata:s:a:1",
                "language=eng",
                "-metadata:s:a:1",
                "title=Original",
            ])
            .arg(&mkv_path)
            .status()
            .unwrap();
        assert!(status.success(), "FFmpeg should synthesize 2-audio-track MKV");
    } else {
        let mut fake = vec![0x1A, 0x45, 0xDF, 0xA3, 0x9F, 0x42, 0x82];
        fake.extend_from_slice(b"matroska____V_MPEG4/ISO/AVC____A_AAC____");
        fake.resize(64 * 1024, 0x11);
        std::fs::write(&mkv_path, &fake).unwrap();
    }

    let desc: MediaDescriptor = http
        .post(format!(
            "http://{}/api/rooms/{}/media/local-path",
            addr, created.room_id
        ))
        .json(&serde_json::json!({
            "host_token": created.host_token,
            "file_path": mkv_path.to_string_lossy()
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    assert!(!desc.subtitles.is_empty(), "Sibling SRT should be auto-loaded");

    // 4. Test Host SetSubtitleOffset -> broadcast to Guest + shifted WebVTT served by HTTP
    ws_send(
        &mut host_ws,
        &ClientMessage::SetSubtitleOffset { offset_ms: 1_500.0 },
    )
    .await;

    let got_offset = loop {
        if let ServerMessage::SubtitleOffsetUpdated { offset_ms } =
            ws_recv_server(&mut guest_ws).await
        {
            break offset_ms;
        }
    };
    assert!((got_offset - 1_500.0).abs() < 0.1);

    let sub_url = format!("http://{}{}", addr, desc.subtitles[0].url);
    let vtt_body = http.get(&sub_url).send().await.unwrap().text().await.unwrap();
    assert!(
        vtt_body.contains("00:00:02.500 --> 00:00:04.500"),
        "Server VTT should reflect +1500ms Host offset, got:\n{}",
        vtt_body
    );

    // 5. If FFmpeg/ffprobe is installed, test multi-audio detection, SelectAudioTrack WS switch, and HLS playlist + segment!
    if has_ffmpeg && sync_server::network::find_ffprobe_binary().is_some() {
        assert_eq!(desc.audio_tracks.len(), 2, "Expected 2 audio tracks from ffprobe");
        assert!(desc.video_remux_safe, "H.264 yuv420p should be zero-CPU remux safe");
        assert!(desc.hls_url.is_some());

        // Host switches audio track from 0 (Português) -> 1 (Inglês)
        ws_send(
            &mut host_ws,
            &ClientMessage::SelectAudioTrack {
                audio_track_index: 1,
            },
        )
        .await;

        let updated_media = loop {
            if let ServerMessage::AudioTrackUpdated { media, .. } =
                ws_recv_server(&mut guest_ws).await
            {
                break media;
            }
        };
        assert_eq!(updated_media.active_audio_track, 1);
        let hls_url = updated_media.hls_url.expect("HLS URL for track 1");
        assert!(hls_url.contains("/hls/a1/index.m3u8"));

        // Fetch HLS playlist & verify fMP4 init + segments are served cleanly!
        let m3u8 = http
            .get(format!("http://{}{}", addr, hls_url))
            .send()
            .await
            .unwrap();
        assert_eq!(m3u8.status().as_u16(), 200);
        let m3u8_txt = m3u8.text().await.unwrap();
        assert!(m3u8_txt.contains("#EXTM3U"));
        assert!(m3u8_txt.contains("init.mp4"));
        assert!(m3u8_txt.contains(".m4s"));

        let init_resp = http
            .get(format!(
                "http://{}/api/rooms/{}/hls/a1/init.mp4",
                addr, created.room_id
            ))
            .send()
            .await
            .unwrap();
        assert_eq!(init_resp.status().as_u16(), 200);
        assert!(init_resp.bytes().await.unwrap().len() > 64);
    }

    let _ = std::fs::remove_dir_all(&temp_dir);
}

#[tokio::test]
async fn streamer_mode_live_delay_consensus_and_media_provider_delegation_work() {
    let addr = spawn_test_server().await;
    let http = reqwest::Client::new();

    // 1. Create room in Streamer Mode with Twitch live URL
    let created: CreateRoomResponse = http
        .post(format!("http://{}/api/rooms", addr))
        .json(&serde_json::json!({
            "room_name": "Watch Party Twitch",
            "mode": "streamer",
            "streamer_live_url": "https://www.twitch.tv/canal_teste"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created.mode, sync_core::RoomMode::Streamer);

    // 2. Connect Streamer (Host), Friend (to be delegated Media Provider), and Viewer
    let ws_url = format!("ws://{}/ws", addr);
    let (mut host_ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    ws_send(
        &mut host_ws,
        &ClientMessage::Join {
            room_id: created.room_id.clone(),
            name: "Streamer".into(),
            host_token: Some(created.host_token.clone()),
            password: None,
        },
    )
    .await;
    let host_joined = ws_recv_server(&mut host_ws).await;
    match host_joined {
        ServerMessage::Joined { snapshot, .. } => {
            assert_eq!(snapshot.room_mode, sync_core::RoomMode::Streamer);
            assert!(!snapshot.settings.auto_pause_on_buffer);
            assert_eq!(snapshot.settings.min_buffer_secs, 0.0);
        }
        other => panic!("Expected Joined, got {:?}", other),
    }

    let (mut friend_ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    ws_send(
        &mut friend_ws,
        &ClientMessage::Join {
            room_id: created.room_id.clone(),
            name: "AmigoMod".into(),
            host_token: None,
            password: None,
        },
    )
    .await;
    let friend_peer_id = match ws_recv_server(&mut friend_ws).await {
        ServerMessage::Joined { peer_id, .. } => peer_id,
        other => panic!("Expected Joined for friend, got {:?}", other),
    };

    let (mut viewer_ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    ws_send(
        &mut viewer_ws,
        &ClientMessage::Join {
            room_id: created.room_id.clone(),
            name: "Viewer1".into(),
            host_token: None,
            password: None,
        },
    )
    .await;
    let _ = ws_recv_server(&mut viewer_ws).await;

    // 3. Host delegates AmigoMod as Media Provider -> ONLY AmigoMod receives secret provider_token!
    ws_send(
        &mut host_ws,
        &ClientMessage::SetMediaProvider {
            target_peer_id: Some(friend_peer_id.clone()),
        },
    )
    .await;

    let provider_token = loop {
        if let ServerMessage::MediaProviderUpdated {
            peer_id,
            provider_token,
            ..
        } = ws_recv_server(&mut friend_ws).await
        {
            assert_eq!(peer_id.as_deref(), Some(friend_peer_id.as_str()));
            break provider_token.expect("Delegated friend must receive provider_token");
        }
    };

    // Viewer MUST NOT receive provider_token
    loop {
        if let ServerMessage::MediaProviderUpdated {
            peer_id,
            provider_token,
            ..
        } = ws_recv_server(&mut viewer_ws).await
        {
            assert_eq!(peer_id.as_deref(), Some(friend_peer_id.as_str()));
            assert!(provider_token.is_none(), "Regular viewer must never get provider_token");
            break;
        }
    }

    // 4. Delegated friend loads a YouTube video for the room using provider_token!
    let loaded: MediaDescriptor = http
        .post(format!(
            "http://{}/api/rooms/{}/media/link",
            addr, created.room_id
        ))
        .json(&serde_json::json!({
            "host_token": provider_token,
            "url": "https://youtu.be/dQw4w9WgXcQ"
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(loaded.mode, sync_core::MediaSourceMode::YouTube);

    // 5. Streamer triggers live sync marker ("JÁ!" / "BOTÃO!") -> both guests report delays -> consensus median!
    ws_send(&mut host_ws, &ClientMessage::TriggerLiveMarker).await;
    let marker_id = loop {
        if let ServerMessage::LiveMarkerUpdated {
            marker: Some(m),
        } = ws_recv_server(&mut viewer_ws).await
        {
            assert_eq!(m.sample_count, 0);
            break m.marker_id;
        }
    };

    ws_send(
        &mut friend_ws,
        &ClientMessage::ReportLiveDelay {
            marker_id,
            delay_ms: 58_000.0,
        },
    )
    .await;
    ws_send(
        &mut viewer_ws,
        &ClientMessage::ReportLiveDelay {
            marker_id,
            delay_ms: 62_000.0,
        },
    )
    .await;

    let final_consensus = loop {
        if let ServerMessage::LiveMarkerUpdated {
            marker: Some(m),
        } = ws_recv_server(&mut host_ws).await
        {
            if m.sample_count == 2 {
                break m.consensus_delay_ms.unwrap();
            }
        }
    };
    assert!(
        (final_consensus - 60_000.0).abs() < 0.1,
        "Expected median 60000ms, got {}",
        final_consensus
    );

    // 6. Streamer Play MUST skip barrier immediately (never wait on viewers!)
    ws_send(
        &mut host_ws,
        &ClientMessage::RequestPlay {
            media_ms: 10_000.0,
            playback_rate: Some(1.0),
        },
    )
    .await;
    loop {
        if let ServerMessage::TimelineUpdate { timeline, .. } = ws_recv_server(&mut host_ws).await {
            if timeline.is_playing {
                assert!(
                    !timeline.waiting_barrier,
                    "Streamer mode must start immediately without blocking on viewers"
                );
                break;
            }
        }
    }
}

#[tokio::test]
async fn mov_pcm_audio_triggers_hls_transcode_and_user_ready_button_syncs() {
    let has_ffmpeg = sync_server::network::find_ffmpeg_binary().is_some();
    let addr = spawn_test_server_opts(has_ffmpeg).await;
    let http = reqwest::Client::new();

    let created: CreateRoomResponse = http
        .post(format!("http://{}/api/rooms", addr))
        .json(&serde_json::json!({ "room_name": "Sala MOV & Pronto" }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    let ws_url = format!("ws://{}/ws", addr);
    let (mut host_ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    ws_send(
        &mut host_ws,
        &ClientMessage::Join {
            room_id: created.room_id.clone(),
            name: "Host".into(),
            host_token: Some(created.host_token.clone()),
            password: None,
        },
    )
    .await;
    let _ = ws_recv_server(&mut host_ws).await;

    let (mut guest_ws, _) = tokio_tungstenite::connect_async(&ws_url).await.unwrap();
    ws_send(
        &mut guest_ws,
        &ClientMessage::Join {
            room_id: created.room_id.clone(),
            name: "Convidado".into(),
            host_token: None,
            password: None,
        },
    )
    .await;
    let _ = ws_recv_server(&mut guest_ws).await;

    // 1. Test Ready Check button (`SetUserReady`) across Host & Guest
    ws_send(&mut guest_ws, &ClientMessage::SetUserReady { ready: true }).await;
    loop {
        if let ServerMessage::PeersUpdated { peers, .. } = ws_recv_server(&mut host_ws).await {
            if peers.iter().any(|p| p.name == "Convidado" && p.user_ready) {
                break;
            }
        }
    }

    // 2. Synthesize a real QuickTime .MOV with uncompressed PCM (pcm_s16le) audio (the exact format that is silent in Firefox!)
    let temp_dir = std::env::temp_dir().join(format!("cinesync_mov_{}", created.room_id));
    std::fs::create_dir_all(&temp_dir).unwrap();
    let mov_path = temp_dir.join("video_iphone_pcm.mov");

    if let Some(ffmpeg) = sync_server::network::find_ffmpeg_binary() {
        let status = std::process::Command::new(ffmpeg)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=3:size=320x240:rate=24",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=3",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
                "-c:a",
                "pcm_s16le",
            ])
            .arg(&mov_path)
            .status()
            .unwrap();
        assert!(status.success(), "FFmpeg should synthesize QuickTime MOV with PCM audio");
    } else {
        let mut fake = vec![0x00, 0x00, 0x00, 0x14];
        fake.extend_from_slice(b"ftypqt  ____avc1____sowt____");
        fake.resize(64 * 1024, 0x22);
        std::fs::write(&mov_path, &fake).unwrap();
    }

    let desc: MediaDescriptor = http
        .post(format!(
            "http://{}/api/rooms/{}/media/local-path",
            addr, created.room_id
        ))
        .json(&serde_json::json!({
            "host_token": created.host_token,
            "file_path": mov_path.to_string_lossy()
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();

    assert!(
        desc.inspection.needs_audio_transcode,
        "QuickTime MOV with PCM audio MUST flag needs_audio_transcode=true so Firefox gets HLS AAC audio!"
    );
    assert!(
        !desc.inspection.firefox_native_likely,
        "QuickTime MOV MUST set firefox_native_likely=false"
    );

    // Loading a new media must reset user_ready back to false for everyone
    loop {
        if let ServerMessage::PeersUpdated { peers, .. } = ws_recv_server(&mut guest_ws).await {
            if peers.iter().all(|p| !p.user_ready) {
                break;
            }
        }
    }

    // Verify HLS fMP4 + AAC stream actually generates and serves HTTP 200 OK for this MOV!
    if has_ffmpeg {
        let hls_url = desc.hls_url.expect("MOV must expose HLS URL when FFmpeg is present");
        let resp = http
            .get(format!("http://{}{}", addr, hls_url))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let body = resp.text().await.unwrap();
        assert!(body.contains("#EXTM3U") && body.contains("init.mp4"));
    }

    let _ = std::fs::remove_dir_all(&temp_dir);
}
