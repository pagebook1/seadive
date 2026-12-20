//! Manual, on-device regression test. No microphone or planner. Only a matching
//! GitHub search can be opened, and only with a separate explicit opt-in.
use std::{
    sync::mpsc,
    time::{Duration, Instant},
};
use updraft_app::{
    dictation::Vocabulary,
    live_session::{LiveAction, LiveSession},
};
use updraft_protocol::Command;
use updraft_voice::{debug::start_live_from_feeder, LiveEvent};

#[tokio::test]
#[ignore = "requires a local 16 kHz mono PCM WAV and on-device macOS speech"]
async fn replay_direct_request() {
    let path = std::env::var("SEADIVE_WAV").unwrap();
    let expected = std::env::var("SEADIVE_QUERY").ok();
    let target = if let Some(query) = &expected {
        assert!(
            !query.is_empty()
                && query
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c))
        );
        format!("https://github.com/search?q={query}")
    } else {
        std::env::var("SEADIVE_EXPECT_URL").unwrap()
    };
    let mut memory = updraft_app::memory::TaskMemory::default();
    let vocab = Vocabulary::load(&updraft_app::settings::app_data_dir());
    let mut wav = hound::WavReader::open(path).unwrap();
    assert_eq!(
        (
            wav.spec().channels,
            wav.spec().sample_rate,
            wav.spec().bits_per_sample
        ),
        (1, 16000, 16)
    );
    if let Ok(profile) = std::env::var("SEADIVE_REPLAY_PROFILE") {
        let task = format!("Go to my GitHub profile {profile}");
        memory.remember(
            &task,
            &format!("https://github.com/{profile}"),
            Instant::now(),
        );
    }
    if std::env::var("SEADIVE_PTT").as_deref() == Ok("1") {
        let samples = wav.samples::<i16>().collect::<Result<Vec<_>, _>>().unwrap();
        let start = Instant::now();
        let raw = updraft_voice::transcribe(&updraft_voice::Recording {
            samples,
            sample_rate: 16000,
        })
        .unwrap();
        let task = vocab.correct(&raw);
        eprintln!(
            "Push-to-talk {:?}, raw {raw:?}, task {task:?}",
            start.elapsed()
        );
        let plan = updraft_app::intent::with_memory(&task, &memory, Instant::now())
            .unwrap()
            .unwrap();
        assert_eq!(plan.command, Command::Url { url: target });
        return;
    }
    let mut pcm: Vec<f32> = wav
        .samples::<i16>()
        .map(|s| f32::from(s.unwrap()) / 32768.)
        .collect();
    let duration = Duration::from_secs_f64(pcm.len() as f64 / 16000.);
    pcm.resize(pcm.len() + 64000, 0.);
    let (tx, rx) = mpsc::channel();
    let (listener, mut feeder) = start_live_from_feeder(move |event| {
        if !matches!(event, LiveEvent::Level(_)) {
            let _ = tx.send(event);
        }
    })
    .unwrap();
    let start = Instant::now();
    let mut session = LiveSession::new(start);
    let mut command = None;
    'feed: for (index, chunk) in pcm.chunks(400).enumerate() {
        feeder.push(chunk);
        let deadline = start + Duration::from_millis((index as u64 + 1) * 25);
        while let Ok(event) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            let now = Instant::now();
            match event {
                LiveEvent::Partial(raw) => {
                    let (corrected, known) = vocab.recognize(&raw);
                    if let Some(quiet) = updraft_app::dictation::endpoint_hint(&corrected, known) {
                        listener.hint_complete_phrase(&raw, quiet);
                    }
                    session.on_partial(&corrected, now);
                }
                LiveEvent::Final(raw) => {
                    let text = vocab.correct(&raw);
                    eprintln!(
                        "Speech {:?}, raw {raw:?}, corrected {text:?}",
                        start.elapsed()
                    );
                    let Some(LiveAction::StartTask(task)) = session.on_final(&text, now, false)
                    else {
                        panic!("missing final task")
                    };
                    command = updraft_app::intent::with_memory(&task, &memory, now)
                        .unwrap()
                        .map(|action| action.command);
                    break 'feed;
                }
                LiveEvent::Error(e) => panic!("{e}"),
                _ => {}
            }
        }
        assert_eq!(session.tick(Instant::now(), false), None, "premature task");
    }
    let Some(Command::Url { url }) = command else {
        panic!("no direct link")
    };
    assert_eq!(url, target);
    let routed = start.elapsed();
    if expected.is_some() && std::env::var("SEADIVE_OPEN").as_deref() == Ok("1") {
        updraft_os::launch_link(&url).await.unwrap();
    }
    eprintln!(
        "Audio {duration:?}, after audio {:?}, launch {:?}, total {:?}",
        routed.saturating_sub(duration),
        start.elapsed() - routed,
        start.elapsed()
    );
    listener.stop();
}
