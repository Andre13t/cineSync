pub mod clock;
pub mod controller;
pub mod media;
pub mod protocol;
pub mod reaction;

pub use clock::{ClockEstimate, ClockSample, ClockSyncEngine};
pub use controller::{MediaSyncController, SyncAction, SyncControllerConfig};
pub use media::{
    compute_media_fingerprint, inspect_media_header, is_supported_media_extension,
    parse_remote_media_link, srt_to_webvtt, RemoteMediaLink,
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
}
