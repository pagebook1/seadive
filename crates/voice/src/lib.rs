mod audio;
mod dictation;
mod live;
mod permissions;
mod speech;

use serde::{Deserialize, Serialize};

pub use audio::Recorder;
pub use dictation::normalize_dictation;
pub use live::{LiveEvent, LiveListener};
pub use permissions::{mic_permission, request_mic, request_speech, speech_permission};
pub use speech::transcribe;

#[doc(hidden)]
pub mod debug {
    pub use crate::audio::{
        downmix_to_mono_into, f32_to_i16, rms, write_wav, LinearResampler, TARGET_SAMPLE_RATE,
    };
    pub use crate::live::{start_live_from_feeder, LiveAudioFeeder};
}

/// 16 kHz mono PCM audio recording.
#[derive(Debug, Clone)]
pub struct Recording {
    pub samples: Vec<i16>,
    pub sample_rate: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Perm {
    Granted,
    Denied,
    NotDetermined,
}

#[cfg(test)]
mod tests {
    use std::f32::consts::PI;
    use std::os::unix::fs::PermissionsExt;
    use std::time::Duration;

    use crate::audio::{
        downmix_to_mono, f32_to_i16, read_wav, rms, rms_to_level, write_wav, LevelMeter,
        LinearResampler, TARGET_SAMPLE_RATE,
    };
    use crate::speech::{create_temp_wav, recv_oneshot_timeout, TranscriptAccumulator};
    use crate::Recording;

    #[test]
    fn resampler_identity_passthrough() {
        let input: Vec<f32> = (0..160).map(|i| (i as f32 / 160.0) * 2.0 - 1.0).collect();
        let mut resampler = LinearResampler::new(16_000, 16_000);
        let mut out = Vec::new();
        resampler.process(&input, &mut out);
        assert_eq!(out, input);
    }

    #[test]
    fn resampler_48k_to_16k_preserves_inband_tone_and_length() {
        let src_rate = 48_000u32;
        let dst_rate = TARGET_SAMPLE_RATE;
        let freq = 440.0f32;
        let n_src = src_rate as usize; // 1 second
        let input: Vec<f32> = (0..n_src)
            .map(|i| (2.0 * PI * freq * i as f32 / src_rate as f32).sin())
            .collect();

        let mut resampler = LinearResampler::new(src_rate, dst_rate);
        let mut out = Vec::new();
        resampler.process(&input, &mut out);

        assert_eq!(out.len(), dst_rate as usize);
        // Skip initial filter transient (first 200 samples) and check steady-state RMS.
        let in_rms = rms(&input[600..]);
        let out_rms = rms(&out[200..]);
        let gain_db = 20.0 * (out_rms / in_rms).log10();
        assert!(
            gain_db.abs() < 0.25,
            "expected 440 Hz passband tone near 0 dB, got {gain_db:.2} dB"
        );
    }

    #[test]
    fn resampler_attenuates_12khz_tone_by_at_least_20db() {
        let src_rate = 48_000u32;
        let dst_rate = TARGET_SAMPLE_RATE;
        let freq = 12_000.0f32;
        let n_src = src_rate as usize; // 1 second
        let input: Vec<f32> = (0..n_src)
            .map(|i| (2.0 * PI * freq * i as f32 / src_rate as f32).sin())
            .collect();

        let mut resampler = LinearResampler::new(src_rate, dst_rate);
        let mut out = Vec::new();
        resampler.process(&input, &mut out);

        assert_eq!(out.len(), dst_rate as usize);
        // Skip initial filter transient and measure attenuation in dB.
        let in_rms = rms(&input[600..]);
        let out_rms = rms(&out[200..]);
        let attenuation_db = 20.0 * (in_rms / out_rms.max(1e-9)).log10();
        assert!(
            attenuation_db >= 20.0,
            "expected >= 20 dB attenuation at 12 kHz, got {attenuation_db:.2} dB"
        );
    }

    #[test]
    fn resampler_44100_to_16k_chunked_matches_single_pass() {
        let src_rate = 44_100u32;
        let dst_rate = TARGET_SAMPLE_RATE;
        let input: Vec<f32> = (0..44_100)
            .map(|i| (2.0 * PI * 300.0 * i as f32 / src_rate as f32).sin() * 0.5)
            .collect();

        let mut single = LinearResampler::new(src_rate, dst_rate);
        let mut out_single = Vec::new();
        single.process(&input, &mut out_single);

        let mut chunked = LinearResampler::new(src_rate, dst_rate);
        let mut out_chunked = Vec::new();
        for chunk in input.chunks(257) {
            chunked.process(chunk, &mut out_chunked);
        }

        assert_eq!(out_single.len(), dst_rate as usize);
        assert_eq!(out_chunked.len(), out_single.len());
        for (i, (&a, &b)) in out_single.iter().zip(out_chunked.iter()).enumerate() {
            assert!(
                (a - b).abs() < 1e-5,
                "chunk boundary drift at {i}: single={a}, chunked={b}"
            );
        }
    }

    #[test]
    fn downmix_stereo_to_mono_averages_channels() {
        let stereo = vec![0.2, 0.8, -0.5, 0.5, 1.0, 1.0];
        let mono = downmix_to_mono(&stereo, 2);
        assert_eq!(mono.len(), 3);
        assert!((mono[0] - 0.5).abs() < 1e-6);
        assert!((mono[1] - 0.0).abs() < 1e-6);
        assert!((mono[2] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn level_math_bounds_and_monotonicity() {
        assert_eq!(rms(&[]), 0.0);
        assert_eq!(rms(&[0.0; 128]), 0.0);
        assert_eq!(rms_to_level(0.0), 0.0);
        assert_eq!(rms_to_level(f32::NAN), 0.0);
        assert!((rms(&[1.0; 64]) - 1.0).abs() < 1e-6);
        assert!((rms_to_level(1.0) - 1.0).abs() < 1e-6);

        let quiet = rms_to_level(0.01);
        let mid = rms_to_level(0.1);
        let loud = rms_to_level(0.5);
        assert!(quiet > 0.0 && quiet < mid && mid < loud && loud < 1.0);
    }

    #[test]
    fn level_meter_smooths_and_resets() {
        let meter = LevelMeter::new(0.5);
        assert_eq!(meter.get(), 0.0);

        let first = meter.update(&[1.0; 64]);
        assert!((first - 0.5).abs() < 1e-5);
        assert!((meter.get() - 0.5).abs() < 1e-5);

        let second = meter.update(&[1.0; 64]);
        assert!((second - 0.75).abs() < 1e-5);

        let decay = meter.update(&[0.0; 64]);
        assert!((decay - 0.375).abs() < 1e-5);

        meter.reset();
        assert_eq!(meter.get(), 0.0);
    }

    #[test]
    fn wav_round_trip_preserves_samples_and_rate() {
        let samples: Vec<i16> = (0..1600)
            .map(|i| {
                let s = (2.0 * PI * 440.0 * i as f32 / TARGET_SAMPLE_RATE as f32).sin();
                f32_to_i16(s)
            })
            .collect();
        let original = Recording {
            samples,
            sample_rate: TARGET_SAMPLE_RATE,
        };

        let path = std::env::temp_dir().join(format!(
            "updraft-voice-test-roundtrip-{}.wav",
            std::process::id()
        ));
        write_wav(&path, &original).expect("write_wav should succeed");
        let loaded = read_wav(&path).expect("read_wav should succeed");
        let _ = std::fs::remove_file(&path);

        assert_eq!(loaded.sample_rate, original.sample_rate);
        assert_eq!(loaded.samples, original.samples);
    }

    #[test]
    fn temp_wav_has_0600_permissions_and_cleans_up_on_drop() {
        let original = Recording {
            samples: vec![0, 1000, -1000, 16_000, -16_000],
            sample_rate: TARGET_SAMPLE_RATE,
        };

        let temp_wav = create_temp_wav(&original).expect("create_temp_wav should succeed");
        let path = temp_wav.path().to_path_buf();

        let mode = std::fs::metadata(&path)
            .expect("metadata should exist")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "temp WAV should have 0600 permissions");

        let loaded = read_wav(&path).expect("read_wav should decode temp WAV");
        assert_eq!(loaded.sample_rate, original.sample_rate);
        assert_eq!(loaded.samples, original.samples);

        drop(temp_wav);
        assert!(!path.exists(), "temp WAV should be deleted on drop");
    }

    #[test]
    fn recv_oneshot_timeout_expires() {
        let (_tx, rx) = tokio::sync::oneshot::channel::<()>();
        let err = recv_oneshot_timeout(rx, Duration::from_millis(20))
            .expect_err("should time out when sender never sends");
        assert!(err.to_string().contains("timed out"));
    }

    #[test]
    fn resampler_sanitizes_non_finite_samples() {
        let mut input = vec![0.25f32; 480];
        input[100] = f32::NAN;
        input[200] = f32::INFINITY;
        input[300] = f32::NEG_INFINITY;

        let mut resampler = LinearResampler::new(48_000, TARGET_SAMPLE_RATE);
        let mut out = Vec::new();
        resampler.process(&input, &mut out);

        assert_eq!(out.len(), 160);
        assert!(out.iter().all(|s| s.is_finite()));
    }

    #[test]
    fn transcript_accumulator_appends_separate_finals() {
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let mut acc = TranscriptAccumulator::new(tx);
        acc.on_final_result("Open Notes.");
        acc.on_final_result("Create a new note called groceries.");
        acc.on_final_result("Then type milk and eggs.");
        let (tx, outcome) = acc.on_finish(true, None).expect("should produce outcome");
        let _ = tx.send(outcome);

        let result = rx.try_recv().expect("should resolve on finish");
        assert_eq!(
            result.expect("should succeed"),
            "Open Notes. Create a new note called groceries. Then type milk and eggs."
        );
    }

    #[test]
    fn transcript_accumulator_replaces_cumulative_finals() {
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let mut acc = TranscriptAccumulator::new(tx);
        acc.on_final_result("Open Notes.");
        acc.on_final_result("Open Notes. Create a new note called groceries.");
        acc.on_final_result(
            "Open Notes. Create a new note called groceries. Then type milk and eggs.",
        );
        let (tx, outcome) = acc.on_finish(true, None).expect("should produce outcome");
        let _ = tx.send(outcome);

        let result = rx.try_recv().expect("should resolve on finish");
        assert_eq!(
            result.expect("should succeed"),
            "Open Notes. Create a new note called groceries. Then type milk and eggs."
        );
    }

    #[test]
    fn transcript_accumulator_drops_identical_duplicate_final() {
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let mut acc = TranscriptAccumulator::new(tx);
        acc.on_final_result("Open Notes.");
        acc.on_final_result("Open Notes.");
        acc.on_final_result("Create a new note.");
        acc.on_final_result("Create a new note.");
        let (tx, outcome) = acc.on_finish(true, None).expect("should produce outcome");
        let _ = tx.send(outcome);

        let result = rx.try_recv().expect("should resolve on finish");
        assert_eq!(
            result.expect("should succeed"),
            "Open Notes. Create a new note."
        );
    }

    #[test]
    fn transcript_accumulator_ignores_hypotheses() {
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let mut acc = TranscriptAccumulator::new(tx);
        acc.on_hypothesis("Open note");
        acc.on_final_result("Open Notes.");
        acc.on_hypothesis("Create a new");
        acc.on_final_result("Create a new note called groceries.");
        acc.on_hypothesis("trailing unfinalized draft");
        let (tx, outcome) = acc.on_finish(true, None).expect("should produce outcome");
        let _ = tx.send(outcome);

        let result = rx.try_recv().expect("should resolve on finish");
        assert_eq!(
            result.expect("should succeed"),
            "Open Notes. Create a new note called groceries."
        );
    }

    #[test]
    fn transcript_accumulator_keeps_collected_text_on_trailing_error() {
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let mut acc = TranscriptAccumulator::new(tx);
        acc.on_final_result("Open Safari.");
        let (tx, outcome) = acc
            .on_finish(false, Some("No speech detected".to_string()))
            .expect("should produce outcome");
        let _ = tx.send(outcome);

        let result = rx.try_recv().expect("should resolve on finish");
        assert_eq!(result.expect("should return collected text"), "Open Safari.");
    }

    #[test]
    fn transcript_accumulator_returns_error_when_empty_and_failed() {
        let (tx, mut rx) = tokio::sync::oneshot::channel();
        let mut acc = TranscriptAccumulator::new(tx);
        let (tx, outcome) = acc
            .on_finish(false, Some("No speech detected".to_string()))
            .expect("should produce outcome");
        let _ = tx.send(outcome);

        let result = rx.try_recv().expect("should resolve on finish");
        assert_eq!(
            result.expect_err("should fail when no text collected"),
            "No speech detected"
        );
    }

    #[test]
    fn ring_buffer_wraps_and_sanitizes_non_finite() {
        use crate::audio::PcmRingBuffer;

        let ring = PcmRingBuffer::new(4);
        assert_eq!(ring.push_slice(&[0.25, f32::NAN, f32::INFINITY, -0.5, 0.9]), 4);

        let mut out = Vec::new();
        assert_eq!(ring.pop_into(&mut out, 2), 2);
        assert_eq!(out, vec![0.25, 0.0]);

        // Wrap around write
        assert_eq!(ring.push_slice(&[0.75, -0.75]), 2);
        out.clear();
        assert_eq!(ring.pop_into(&mut out, 10), 4);
        assert_eq!(out, vec![0.0, -0.5, 0.75, -0.75]);
    }

    #[test]
    fn live_state_machine_silence_endpointing() {
        use crate::live::{
            ChunkAction, LiveStateMachine, ROLLOVER_DURATION, SILENCE_ENDPOINT_DURATION,
            SILENCE_RMS_THRESHOLD,
        };

        let mut sm = LiveStateMachine::new(
            SILENCE_RMS_THRESHOLD,
            SILENCE_ENDPOINT_DURATION,
            ROLLOVER_DURATION,
        );

        // Silence before any speech should never trigger EndUtterance.
        for _ in 0..20 {
            assert_eq!(
                sm.on_audio_chunk(0.001, Duration::from_millis(100)),
                ChunkAction::Continue
            );
        }

        // Speech arrives.
        assert_eq!(
            sm.on_audio_chunk(0.05, Duration::from_millis(100)),
            ChunkAction::Continue
        );
        assert_eq!(sm.on_partial("Open Notes"), Some("Open Notes".to_string()));

        // 700 ms of silence is not enough yet.
        assert_eq!(
            sm.on_audio_chunk(0.001, Duration::from_millis(400)),
            ChunkAction::Continue
        );
        assert_eq!(
            sm.on_audio_chunk(0.001, Duration::from_millis(300)),
            ChunkAction::Continue
        );

        // Another burst of speech resets the silence timer.
        assert_eq!(
            sm.on_audio_chunk(0.04, Duration::from_millis(100)),
            ChunkAction::Continue
        );
        assert_eq!(
            sm.on_audio_chunk(0.001, Duration::from_millis(700)),
            ChunkAction::Continue
        );

        // Reaching 800 ms of silence after speech triggers EndUtterance.
        assert_eq!(
            sm.on_audio_chunk(0.001, Duration::from_millis(100)),
            ChunkAction::EndUtterance
        );
    }

    #[test]
    fn live_state_machine_suppresses_empty_and_duplicate_finals() {
        use crate::live::LiveStateMachine;

        let mut sm = LiveStateMachine::with_defaults();

        // Empty and whitespace partials/finals are suppressed.
        assert_eq!(sm.on_partial(""), None);
        assert_eq!(sm.on_partial("   "), None);
        assert_eq!(sm.on_recognizer_final(""), None);
        assert_eq!(sm.on_recognizer_final("   \n\t "), None);
        assert_eq!(sm.take_fallback_final(), None);

        // Duplicate partials are suppressed.
        assert_eq!(sm.on_partial("Open Safari"), Some("Open Safari".to_string()));
        assert_eq!(sm.on_partial("Open Safari"), None);

        // Recognizer final emits once; repeated final or fallback is suppressed.
        assert_eq!(
            sm.on_recognizer_final("Open Safari."),
            Some("Open Safari.".to_string())
        );
        assert_eq!(sm.on_recognizer_final("Open Safari."), None);
        assert_eq!(sm.take_fallback_final(), None);

        // After starting a new request with NO speech, a stray duplicate final is suppressed.
        sm.on_new_request();
        assert_eq!(sm.on_recognizer_final("Open Safari."), None);

        // After new speech arrives on a fresh request, fallback final emits once and not twice.
        sm.on_new_request();
        assert_eq!(sm.on_partial("Close tab"), Some("Close tab".to_string()));
        assert_eq!(sm.take_fallback_final(), Some("Close tab".to_string()));
        assert_eq!(sm.take_fallback_final(), None);
        assert_eq!(sm.on_recognizer_final("Close tab"), None);
    }

    #[test]
    fn live_state_machine_rollover_timer_on_silence_and_continuous_speech() {
        use crate::live::{ChunkAction, LiveStateMachine};

        let mut sm = LiveStateMachine::new(
            0.01,
            Duration::from_millis(800),
            Duration::from_secs(50),
        );

        // 49 s of pure silence -> still Continue.
        assert_eq!(
            sm.on_audio_chunk(0.0, Duration::from_secs(49)),
            ChunkAction::Continue
        );
        // Reaching 50 s -> Rollover.
        assert_eq!(
            sm.on_audio_chunk(0.0, Duration::from_secs(1)),
            ChunkAction::Rollover
        );

        // Reset for fresh request; continuous speech for 50 s without pause -> Rollover.
        sm.on_new_request();
        for _ in 0..49 {
            assert_eq!(
                sm.on_audio_chunk(0.08, Duration::from_secs(1)),
                ChunkAction::Continue
            );
        }
        assert_eq!(
            sm.on_audio_chunk(0.08, Duration::from_secs(1)),
            ChunkAction::Rollover
        );
    }

    #[test]
    fn live_emitter_never_fires_after_stop_even_reentrant() {
        use crate::live::{Emitter, LiveEvent};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, OnceLock};

        let running = Arc::new(AtomicBool::new(true));
        let count = Arc::new(AtomicUsize::new(0));
        let slot: Arc<OnceLock<Arc<AtomicBool>>> = Arc::new(OnceLock::new());
        let _ = slot.set(Arc::clone(&running));

        let cb_count = Arc::clone(&count);
        let cb_slot = Arc::clone(&slot);
        // The callback performs a re-entrant "stop" on its first event.
        let emitter = Emitter::new(
            Arc::clone(&running),
            Arc::new(move |_ev: LiveEvent| {
                cb_count.fetch_add(1, Ordering::SeqCst);
                if let Some(r) = cb_slot.get() {
                    r.store(false, Ordering::Release);
                }
            }),
        );

        assert!(emitter.emit(LiveEvent::Partial("a".into())));
        // A whole batch after the re-entrant stop must be dropped.
        assert!(!emitter.emit(LiveEvent::Partial("b".into())));
        assert!(!emitter.emit(LiveEvent::Final("c".into())));
        assert!(!emitter.emit(LiveEvent::Level(0.5)));
        assert!(!emitter.emit(LiveEvent::Error("x".into())));
        assert_eq!(count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn live_state_machine_soft_speaker_not_cut_by_partial_changes() {
        use crate::live::{ChunkAction, LiveStateMachine};

        let mut sm = LiveStateMachine::with_defaults();
        // Establish a noise floor.
        for _ in 0..10 {
            sm.on_audio_chunk(0.001, Duration::from_millis(100));
        }
        // Soft speech just above the (adaptive) threshold, then below-threshold gaps that keep
        // producing new partials: must never end the utterance.
        assert!(0.004 > sm.threshold());
        sm.on_audio_chunk(0.004, Duration::from_millis(100));
        for i in 0..20 {
            assert!(sm.on_partial(&format!("word {i}")).is_some());
            assert_eq!(
                sm.on_audio_chunk(0.002, Duration::from_millis(700)),
                ChunkAction::Continue
            );
        }
        // No partial change for 800 ms of silence -> end.
        assert_eq!(
            sm.on_audio_chunk(0.002, Duration::from_millis(100)),
            ChunkAction::EndUtterance
        );
    }

    #[test]
    fn live_state_machine_partial_change_resets_silence_window() {
        use crate::live::{ChunkAction, LiveStateMachine};

        let mut sm = LiveStateMachine::with_defaults();
        sm.on_audio_chunk(0.05, Duration::from_millis(100));
        assert_eq!(
            sm.on_audio_chunk(0.0, Duration::from_millis(700)),
            ChunkAction::Continue
        );
        // New partial inside the window restarts it.
        sm.on_partial("hello");
        assert_eq!(
            sm.on_audio_chunk(0.0, Duration::from_millis(700)),
            ChunkAction::Continue
        );
        assert_eq!(
            sm.on_audio_chunk(0.0, Duration::from_millis(100)),
            ChunkAction::EndUtterance
        );
    }

    #[test]
    fn live_state_machine_adaptive_threshold() {
        use crate::live::{LiveStateMachine, SILENCE_RMS_THRESHOLD};

        let mut sm = LiveStateMachine::with_defaults();
        assert_eq!(sm.threshold(), SILENCE_RMS_THRESHOLD);
        for _ in 0..50 {
            sm.on_audio_chunk(0.01, Duration::from_millis(100));
        }
        // Noisy room: threshold ~= floor * 2.5, well above the minimum.
        let t = sm.threshold();
        assert!(t > 0.02 && t < 0.03, "threshold {t}");
        // Noise-level audio is not speech in a noisy room.
        sm.on_audio_chunk(0.012, Duration::from_millis(100));
        assert!(!sm.has_pending_speech());
        // Non-finite RMS never poisons the floor.
        sm.on_audio_chunk(f32::NAN, Duration::from_millis(100));
        assert!(sm.threshold().is_finite());
    }

    #[test]
    fn live_state_machine_wall_clock_rollover() {
        use crate::live::{ChunkAction, LiveStateMachine};

        let mut sm = LiveStateMachine::new(0.003, Duration::from_millis(800), Duration::from_secs(50));
        assert_eq!(sm.on_wall_time(Duration::from_secs(49)), ChunkAction::Continue);
        // Audio chunks stalled, but wall time passes the limit.
        assert_eq!(sm.on_wall_time(Duration::from_secs(51)), ChunkAction::Rollover);
        sm.on_new_request();
        assert_eq!(sm.on_wall_time(Duration::from_secs(1)), ChunkAction::Continue);
    }

    #[test]
    fn live_callback_processor_never_grows_scratch() {
        use crate::audio::{LiveCallbackProcessor, PcmRingBuffer};

        // 8 kHz stereo (Bluetooth-like) upsampled to 16 kHz with an oversized callback.
        let mut proc = LiveCallbackProcessor::new(8_000, 2);
        let before = proc.capacities();
        let ring = PcmRingBuffer::new(200_000);
        let data = vec![0.1f32; 30_000 * 2];
        proc.process(&data, &ring);
        assert_eq!(proc.capacities(), before);

        let mut out = Vec::new();
        let n = ring.pop_into(&mut out, 200_000);
        assert!(n > 50_000, "expected ~60k upsampled samples, got {n}");

        // 48 kHz mono with a >8192-frame callback.
        let mut proc = LiveCallbackProcessor::new(48_000, 1);
        let before = proc.capacities();
        proc.process(&vec![0.2f32; 20_000], &ring);
        assert_eq!(proc.capacities(), before);
    }
}
