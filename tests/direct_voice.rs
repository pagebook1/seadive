use std::time::{Duration, Instant};
use updraft_app::{
    commands::quick_label,
    live_session::{LiveAction, LiveSession},
};

#[test]
fn one_spoken_request_yields_one_direct_search() {
    let t = Instant::now();
    let mut session = LiveSession::new(t);
    for (i, phrase) in [
        "go to GitHub",
        "go to GitHub and search for",
        "go to GitHub and search for ocean",
    ]
    .iter()
    .enumerate()
    {
        let now = t + Duration::from_secs(i as u64);
        session.on_partial(phrase, now);
        assert_eq!(session.tick(now + Duration::from_millis(800), false), None);
    }
    let task = "go to GitHub and search for ocean_v2";
    assert_eq!(
        session.on_final(task, t + Duration::from_secs(3), false),
        Some(LiveAction::StartTask(task.into()))
    );
    assert_eq!(quick_label(task.into()), Some("Search"));
    assert_eq!(session.tick(t + Duration::from_secs(4), false), None);
}

#[test]
fn preview_uses_real_route_and_preserves_fallback() {
    assert_eq!(quick_label("open github.com".into()), Some("Open"));
    assert_eq!(quick_label("open Safari".into()), Some("Open"));
    assert_eq!(
        quick_label("search GitHub for Rust and send it to Dana".into()),
        None
    );
    assert_eq!(quick_label("search for delete my account".into()), None);
}

#[test]
fn polite_search_waits_for_the_query() {
    for partial in [
        "Could you please go to GitHub",
        "GitHub search for",
        "Navigate to GitHub and",
    ] {
        let t = Instant::now();
        let mut session = LiveSession::new(t);
        session.on_partial(partial, t);
        assert_eq!(session.tick(t + Duration::from_millis(800), false), None);
    }
}

#[test]
fn direct_history_commits_once_for_each_outcome() {
    let dir = tempfile::tempdir().unwrap();
    let db = updraft_app::history::HistoryStore::open(dir.path()).unwrap();
    for (status, step) in [
        ("finished", "done"),
        ("failed", "failed"),
        ("stopped", "skipped"),
    ] {
        let id = db.create_task("open Safari", "on-device").unwrap();
        db.finish_direct(id, "open", "Open Safari", status, "result")
            .unwrap();
        assert!(db
            .finish_direct(id, "open", "Open Safari", "finished", "duplicate")
            .is_err());
        let detail = db.get_task(id).unwrap().unwrap();
        assert_eq!(detail.summary.status, status);
        assert_eq!(detail.summary.result, "result");
        assert_eq!(detail.steps.len(), 1);
        assert_eq!(detail.steps[0].status, step);
    }
}

#[test]
fn local_names_only_affect_exact_spoken_github_queries() {
    use updraft_app::dictation::Vocabulary;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("github-speech.json"),
        r#"{"ocean v2":"ocean_v2","unsafe":"foo and click"}"#,
    )
    .unwrap();
    let vocab = Vocabulary::load(dir.path());
    assert_eq!(
        vocab.correct("Go to get tub and search for Ocean V2."),
        "search GitHub for ocean_v2"
    );
    for input in [
        "Search Google for Ocean V2",
        "Search GitHub for Ocean V2 examples",
        "Open Notes and type get tub",
        "search GitHub for unsafe",
        "https://github.com/search?q=ocean%20v2",
    ] {
        assert_eq!(vocab.correct(input), input);
    }
}

#[test]
fn punctuation_after_search_does_not_start_a_partial_task() {
    let now = Instant::now();
    let mut session = LiveSession::new(now);
    session.on_partial("Get hub search, V2", now);
    assert_eq!(session.tick(now + Duration::from_millis(710), false), None);
    let text = updraft_voice::normalize_dictation("Get hub search, Ocean V2");
    assert_eq!(text, "GitHub search Ocean V2");
    assert_eq!(quick_label(text.clone()), Some("Search"));
    assert_eq!(
        session.on_final(&text, now + Duration::from_millis(840), false),
        Some(LiveAction::StartTask(text))
    );
    assert_eq!(
        updraft_voice::normalize_dictation("Search Google for get hub search, Ocean"),
        "Search Google for get hub search, Ocean"
    );
}
