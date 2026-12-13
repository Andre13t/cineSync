pub mod clock;
pub mod controller;
pub mod media;
pub mod protocol;
pub mod reaction;

pub use clock::{ClockEstimate, ClockSample, ClockSyncEngine};
pub use controller::{
    compute_median_delay_ms, evaluate_delayed_timeline, MediaSyncController, SyncAction,
    SyncControllerConfig,
};
pub use media::{
    compute_media_fingerprint, inspect_media_header, inspect_media_slices,
    is_supported_media_extension, parse_live_embed_url, parse_remote_media_link,
    shift_webvtt_timestamps, srt_to_webvtt, RemoteMediaLink,
};
pub use protocol::*;
pub use reaction::{
    analyze_reaction_submissions, nearest_pulse_offset, summarize_acoustic_reports,
    AcousticClapDetector, PeerReactionSummary, ReactionSyncAnalysis,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clock_sync_converges_under_jitter_and_spikes() {
        let mut engine = ClockSyncEngine::default();
        // True offset: server is +50_000 ms ahead of client monotonic clock.
        let true_offset = 50_000.0;
        let rtts = [
            22.0, 20.0, 180.0, 19.0, 21.0, 18.5, 240.0, 19.2, 20.4, 18.8, 19.5, 19.0,
        ];
        for (i, &rtt) in rtts.iter().enumerate() {
            let t0 = 1000.0 + (i as f64) * 500.0;
            // Inject asymmetric congestion spike on high-RTT packets!
            let up = if rtt > 100.0 { rtt * 0.85 } else { rtt * 0.5 };
            let down = rtt - up;
            let t1 = t0 + up + true_offset;
            let t2 = t1 + 0.5;
            let t3 = t0 + up + 0.5 + down;
            engine.record_pong(t0, t1, t2, t3);
        }
        assert!(engine.is_locked());
        let est = engine.estimate();
        let err = (est.offset_ms - true_offset).abs();
        assert!(
            err < 3.0,
            "Clock offset error should be < 3ms even with congestion spikes, got {:.2}ms",
            err
        );
        assert!(est.uncertainty_ms < 15.0);
    }

    #[test]
    fn pll_controller_converges_without_hard_seek_for_small_drift() {
        let mut ctrl = MediaSyncController::default();
        let timeline = PlaybackTimeline {
            seq: 1,
            is_playing: true,
            anchor_media_ms: 10_000.0,
            anchor_server_ms: 100_000.0,
            playback_rate: 1.0,
            waiting_barrier: false,
        };

        // Simulate client starting 120ms behind target and stepping 50ms per tick
        let mut media_ms = 9_880.0;
        let mut server_ms = 100_000.0;
        let mut client_ms = 50_000.0;
        let mut hard_seeks = 0;

        for _ in 0..160 {
            let action = ctrl.evaluate(&timeline, server_ms, client_ms, media_ms, false, 4, true);
            match action {
                SyncAction::PlayWithRate { playback_rate, .. } => {
                    media_ms += 50.0 * playback_rate;
                }
                SyncAction::HardSeek { .. } => {
                    hard_seeks += 1;
                }
                _ => {}
            }
            server_ms += 50.0;
            client_ms += 50.0;
        }

        assert_eq!(hard_seeks, 0, "120ms drift should converge smoothly via micro-warp without hard seeking");
        let final_drift = (media_ms - timeline.expected_media_ms(server_ms)).abs();
        assert!(
            final_drift < 16.0,
            "Final drift should converge inside deadband, got {:.2}ms",
            final_drift
        );
    }

    #[test]
    fn scheduled_future_start_respects_personal_bluetooth_offset() {
        let mut ctrl = MediaSyncController::default();
        // User has 150ms Bluetooth headphone lag -> advance playback by +150ms
        ctrl.personal_offset_ms = 150.0;

        let timeline = PlaybackTimeline {
            seq: 2,
            is_playing: true,
            anchor_media_ms: 5_000.0,
            anchor_server_ms: 20_000.0,
            playback_rate: 1.0,
            waiting_barrier: false,
        };

        // At server_now = 19_800ms, effective start is 20_000 - 150 = 19_850ms => still waits 50ms
        let a1 = ctrl.evaluate(&timeline, 19_800.0, 1_000.0, 5_000.0, true, 4, true);
        assert!(matches!(
            a1,
            SyncAction::WaitForScheduledStart { wait_ms, .. } if (wait_ms - 50.0).abs() < 1.0
        ));

        // At server_now = 19_850ms, Bluetooth user starts playing so sound hits ears at 20_000ms!
        let a2 = ctrl.evaluate(&timeline, 19_850.0, 1_050.0, 5_000.0, false, 4, true);
        assert!(matches!(a2, SyncAction::PlayWithRate { .. }));
    }

    #[test]
    fn mkv_inspection_detects_ebml_codecs_and_ac3_warning() {
        let mut fake_mkv = vec![0x1A, 0x45, 0xDF, 0xA3, 0x9F, 0x42, 0x82];
        fake_mkv.extend_from_slice(b"matroska____V_MPEG4/ISO/AVC____A_AC3____S_TEXT/UTF8");
        let info = inspect_media_header("filme_teste.mpk", &fake_mkv);
        assert!(info.container.contains("Matroska"));
        assert!(info.video_codecs.iter().any(|c| c.contains("H.264")));
        assert!(info.audio_codecs.iter().any(|c| c.contains("AC-3")));
        assert!(info.needs_audio_transcode);
        assert!(!info.subtitle_tracks.is_empty());
    }

    #[test]
    fn srt_to_vtt_conversion_is_valid() {
        let srt = "1\r\n00:00:01,500 --> 00:00:04,250\r\nOlá mundo!\r\nSegunda linha.\r\n\r\n2\r\n00:00:05,000 --> 00:00:07,000\r\nSincronizado!";
        let vtt = srt_to_webvtt(srt);
        assert!(vtt.starts_with("WEBVTT\n\n"));
        assert!(vtt.contains("00:00:01.500 --> 00:00:04.250"));
        assert!(vtt.contains("Olá mundo!"));
        assert!(!vtt.contains("00:00:01,500"));
    }

    #[test]
    fn webvtt_timestamp_shift_handles_positive_negative_and_settings() {
        let vtt = "WEBVTT\n\n00:00:01.000 --> 00:00:03.500 align:center\nPrimeira fala\n\n00:01:00.250 --> 00:01:02.750\nSegunda fala\n";
        let delayed = shift_webvtt_timestamps(vtt, 1_500.0);
        assert!(delayed.contains("00:00:02.500 --> 00:00:05.000 align:center"));
        assert!(delayed.contains("00:01:01.750 --> 00:01:04.250"));

        let early = shift_webvtt_timestamps(vtt, -2_000.0);
        assert!(early.contains("00:00:00.000 --> 00:00:01.500 align:center"));
        assert!(early.contains("00:00:58.250 --> 00:01:00.750"));
    }

    #[test]
    fn reaction_analysis_flags_bluetooth_lag_and_suggests_offset() {
        let subs = vec![
            ReactionSubmission {
                peer_id: "a".into(),
                peer_name: "Host".into(),
                round: 1,
                reaction_ms: 210.0,
                pressed_server_ms: 10210.0,
                personal_offset_ms: 0.0,
                clock_uncertainty_ms: 4.0,
                source: "manual".into(),
            },
            ReactionSubmission {
                peer_id: "a".into(),
                peer_name: "Host".into(),
                round: 2,
                reaction_ms: 220.0,
                pressed_server_ms: 20220.0,
                personal_offset_ms: 0.0,
                clock_uncertainty_ms: 4.0,
                source: "manual".into(),
            },
            ReactionSubmission {
                peer_id: "b".into(),
                peer_name: "AmigoBT".into(),
                round: 1,
                reaction_ms: 390.0,
                pressed_server_ms: 10390.0,
                personal_offset_ms: 0.0,
                clock_uncertainty_ms: 6.0,
                source: "manual".into(),
            },
            ReactionSubmission {
                peer_id: "b".into(),
                peer_name: "AmigoBT".into(),
                round: 2,
                reaction_ms: 400.0,
                pressed_server_ms: 20400.0,
                personal_offset_ms: 0.0,
                clock_uncertainty_ms: 6.0,
                source: "manual".into(),
            },
        ];
        let analysis = analyze_reaction_submissions(&subs);
        assert_eq!(analysis.verdict, "AJUSTE RECOMENDADO");
        assert!(analysis.inter_peer_spread_ms > 150.0);
        let bt = analysis
            .peer_summaries
            .iter()
            .find(|p| p.peer_name == "AmigoBT")
            .unwrap();
        assert!(bt.suggested_offset_delta_ms > 50.0);
    }

    #[test]
    fn acoustic_clap_detector_triggers_on_sharp_peak_and_respects_refractory() {
        let mut det = AcousticClapDetector::default();
        let silence = vec![0.005_f32; 256];
        for i in 0..10 {
            assert!(det.process_pcm_frame(&silence, i as f64 * 20.0).is_none());
        }
        let mut clap = vec![0.01_f32; 256];
        clap[120] = 0.72;
        assert!(det.process_pcm_frame(&clap, 300.0).is_some());
        // Inside 350ms refractory window -> should NOT double-trigger
        assert!(det.process_pcm_frame(&clap, 400.0).is_none());
        // After refractory window -> triggers again
        assert!(det.process_pcm_frame(&clap, 700.0).is_some());
    }

    #[test]
    fn remote_link_parser_handles_youtube_gdrive_and_direct_urls() {
        assert_eq!(
            parse_remote_media_link("https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=1m30s").unwrap(),
            RemoteMediaLink::YouTube {
                video_id: "dQw4w9WgXcQ".into(),
                start_secs: Some(90),
            }
        );
        assert_eq!(
            parse_remote_media_link("https://youtu.be/dQw4w9WgXcQ?t=45").unwrap(),
            RemoteMediaLink::YouTube {
                video_id: "dQw4w9WgXcQ".into(),
                start_secs: Some(45),
            }
        );
        assert_eq!(
            parse_remote_media_link("https://www.youtube.com/shorts/abcdefghijk").unwrap(),
            RemoteMediaLink::YouTube {
                video_id: "abcdefghijk".into(),
                start_secs: None,
            }
        );
        assert_eq!(
            parse_remote_media_link(
                "https://drive.google.com/file/d/1AbCdEfGhIjKlMnOpQrStUvWxYz/view?usp=sharing"
            )
            .unwrap(),
            RemoteMediaLink::GoogleDrive {
                file_id: "1AbCdEfGhIjKlMnOpQrStUvWxYz".into(),
            }
        );
        assert_eq!(
            parse_remote_media_link("https://drive.google.com/open?id=1234567890_abcdef").unwrap(),
            RemoteMediaLink::GoogleDrive {
                file_id: "1234567890_abcdef".into(),
            }
        );
        assert_eq!(
            parse_remote_media_link("https://cdn.example.com/movies/demo.mkv").unwrap(),
            RemoteMediaLink::DirectUrl {
                url: "https://cdn.example.com/movies/demo.mkv".into(),
            }
        );
    }

    #[test]
    fn delayed_timeline_history_pauses_viewer_after_live_delay() {
        // Streamer plays from 00:00 at T=1000s, then pauses at 11:00 (660s) at T=1660s.
        let history = vec![
            TimelineEvent {
                seq: 1,
                server_ms: 1_000_000.0,
                is_playing: true,
                anchor_media_ms: 0.0,
                playback_rate: 1.0,
            },
            TimelineEvent {
                seq: 2,
                server_ms: 1_660_000.0,
                is_playing: false,
                anchor_media_ms: 660_000.0,
                playback_rate: 1.0,
            },
        ];
        let current = PlaybackTimeline {
            seq: 2,
            is_playing: false,
            anchor_media_ms: 660_000.0,
            anchor_server_ms: 1_660_000.0,
            playback_rate: 1.0,
            waiting_barrier: false,
        };

        // At T=1660s (the exact instant Streamer paused at 11:00), a Viewer with 60s live delay
        // is still watching the live stream at 10:00 -> MUST keep playing at 10:00!
        let (tl_at_pause, wait1) =
            evaluate_delayed_timeline(&history, &current, 1_660_000.0, 60_000.0);
        assert!(wait1.is_none());
        assert!(tl_at_pause.is_playing);
        let viewer_pos = tl_at_pause.expected_media_ms(1_660_000.0 - 60_000.0);
        assert!((viewer_pos - 600_000.0).abs() < 1.0);

        // 60 seconds later (T=1720s), the pause reaches the Viewer on the live stream ->
        // Viewer MUST pause automatically at exact 11:00 (660_000 ms)!
        let (tl_after_60s, _) =
            evaluate_delayed_timeline(&history, &current, 1_720_000.0, 60_000.0);
        assert!(!tl_after_60s.is_playing);
        assert!((tl_after_60s.anchor_media_ms - 660_000.0).abs() < 1.0);

        // Before Streamer's Play reaches live stream (T=1015s with 60s delay -> 45s wait)
        let (tl_early, wait_early) =
            evaluate_delayed_timeline(&history, &current, 1_015_000.0, 60_000.0);
        assert!(!tl_early.is_playing);
        assert!((wait_early.unwrap() - 45_000.0).abs() < 1.0);
    }

    #[test]
    fn live_delay_consensus_median_rejects_outliers_and_parses_live_embeds() {
        let med = compute_median_delay_ms(&[58_000.0, 59_900.0, 60_100.0, 60_300.0, 95_000.0]).unwrap();
        assert!((med - 60_100.0).abs() < 0.1);

        let (lbl_tw, url_tw) = parse_live_embed_url("https://www.twitch.tv/alanzoka", "demo.trycloudflare.com").unwrap();
        assert!(lbl_tw.contains("Twitch"));
        assert!(url_tw.contains("channel=alanzoka") && url_tw.contains("parent=demo.trycloudflare.com"));

        let (lbl_yt, url_yt) = parse_live_embed_url("https://www.youtube.com/live/dQw4w9WgXcQ", "localhost").unwrap();
        assert!(lbl_yt.contains("YouTube"));
        assert!(url_yt.contains("youtube.com/embed/dQw4w9WgXcQ"));
    }

    #[test]
    fn quicktime_mov_with_pcm_audio_flags_firefox_and_audio_transcode() {
        let mut head = Vec::new();
        head.extend_from_slice(&[0x00, 0x00, 0x00, 0x14]);
        head.extend_from_slice(b"ftypqt  ");
        head.extend_from_slice(b"avc1");
        let tail = b"moov...sowt...".to_vec();
        let info = inspect_media_slices("camera_clip.mov", &head, &tail);
        assert!(info.container.contains("QuickTime"));
        assert!(info.needs_audio_transcode);
        assert!(!info.firefox_native_likely);
        assert!(info.audio_codecs.iter().any(|c| c.contains("PCM")));
    }

    #[test]
    fn stall_with_ready_state_1_auto_recovers_via_hard_seek() {
        let mut ctrl = MediaSyncController::default();
        let timeline = PlaybackTimeline {
            seq: 1,
            is_playing: true,
            anchor_media_ms: 10_000.0,
            anchor_server_ms: 100_000.0,
            playback_rate: 1.0,
            waiting_barrier: false,
        };

        // Player stalls at 10_000ms with readyState == 1 (HAVE_METADATA) while server clock advances!
        let mut hard_seek_target = None;
        for step in 0..40 {
            let dt = step as f64 * 100.0;
            let action = ctrl.evaluate_with_seeking(
                &timeline,
                100_000.0 + dt,
                50_000.0 + dt,
                10_000.0,
                false,
                1,
                false,
                true,
            );
            if let SyncAction::HardSeek { seek_to_media_ms, resume_playing, .. } = action {
                assert!(resume_playing);
                hard_seek_target = Some((dt, seek_to_media_ms));
                break;
            }
        }
        let (when_ms, target) = hard_seek_target.expect("readyState=1 stall MUST auto-escape via HardSeek");
        assert!(when_ms <= 1200.0, "Should recover within ~1.1s, took {}ms", when_ms);
        assert!(target >= 10_900.0, "HardSeek should jump forward to live target, got {}", target);
    }

    #[test]
    fn zombie_freeze_with_frozen_current_time_auto_recovers_via_hard_seek() {
        let mut ctrl = MediaSyncController::default();
        let timeline = PlaybackTimeline {
            seq: 1,
            is_playing: true,
            anchor_media_ms: 20_000.0,
            anchor_server_ms: 100_000.0,
            playback_rate: 1.0,
            waiting_barrier: false,
        };

        // Video plays smoothly for 500ms, then freezes at 20_500ms while readyState stays 4 and paused=false!
        let _ = ctrl.evaluate_with_seeking(&timeline, 100_500.0, 50_500.0, 20_500.0, false, 4, false, true);
        let mut recovered = false;
        for step in 1..30 {
            let dt = step as f64 * 100.0;
            let action = ctrl.evaluate_with_seeking(
                &timeline,
                100_500.0 + dt,
                50_500.0 + dt,
                20_500.0, // frozen!
                false,
                4,
                false,
                true,
            );
            if matches!(action, SyncAction::HardSeek { resume_playing: true, .. }) {
                recovered = true;
                break;
            }
        }
        assert!(recovered, "Zombie frozen currentTime MUST auto-recover via HardSeek");
    }

    #[test]
    fn persistent_unconverged_micro_warp_escalates_to_hard_seek() {
        let mut ctrl = MediaSyncController::default();
        let timeline = PlaybackTimeline {
            seq: 1,
            is_playing: true,
            anchor_media_ms: 30_000.0,
            anchor_server_ms: 100_000.0,
            playback_rate: 1.0,
            waiting_barrier: false,
        };

        // Simulate browser ignoring playbackRate so drift stays stuck at -200ms (inside hard_seek_ms=280ms!)
        let mut escalated = false;
        for step in 0..50 {
            let dt = step as f64 * 100.0;
            let action = ctrl.evaluate_with_seeking(
                &timeline,
                100_000.0 + dt,
                50_000.0 + dt,
                30_000.0 + dt - 200.0, // keeps moving at 1.0x, stuck 200ms behind!
                false,
                4,
                false,
                true,
            );
            if matches!(action, SyncAction::HardSeek { .. }) {
                escalated = true;
                break;
            }
        }
        assert!(escalated, "Unconverged -200ms Zone-2 drift MUST escalate to HardSeek within ~2s");
    }

    #[test]
    fn inflight_seeking_waits_without_aborting_and_recovers_if_hung() {
        let mut ctrl = MediaSyncController::default();
        let timeline = PlaybackTimeline {
            seq: 1,
            is_playing: true,
            anchor_media_ms: 5_000.0,
            anchor_server_ms: 100_000.0,
            playback_rate: 1.0,
            waiting_barrier: false,
        };

        // Trigger initial HardSeek at client=50_000
        let a0 = ctrl.evaluate_with_seeking(&timeline, 100_000.0, 50_000.0, 2_000.0, false, 4, false, true);
        assert!(matches!(a0, SyncAction::HardSeek { .. }));

        // At +1200ms (past 900ms cooldown) while browser is STILL seeking: MUST NOT abort seek!
        let a1 = ctrl.evaluate_with_seeking(&timeline, 101_200.0, 51_200.0, 2_000.0, false, 1, true, true);
        assert!(
            matches!(a1, SyncAction::PlayWithRate { status: SyncStatus::Seeking, .. }),
            "In-flight seek < 2.4s must not be aborted"
        );

        // At +2500ms if browser seek is genuinely hung: MUST recover with a fresh HardSeek!
        let a2 = ctrl.evaluate_with_seeking(&timeline, 102_500.0, 52_500.0, 2_000.0, false, 1, true, true);
        assert!(matches!(a2, SyncAction::HardSeek { .. }), "Hung seek >= 2.4s must recover");
    }
}
