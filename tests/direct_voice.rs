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

#[test]
fn spoken_repairs_preserve_content_and_respect_the_last_complete_request() {
    let voice = updraft_app::dictation::Vocabulary::default();
    for (raw, expected) in [
        ("Hey Seadive, open G mail", "open Gmail"),
        ("Search Duck Duck Go for C++", "Search DuckDuckGo for C++"),
        (
            "Open Notes, no, I mean launch Calculator",
            "launch Calculator",
        ),
        ("Open Notes and type get tub", "Open Notes and type get tub"),
        ("Search Google for get tub", "Search Google for get tub"),
        (
            "Type hello, actually open Safari",
            "Type hello, actually open Safari",
        ),
        ("open get tub.example.org", "open get tub.example.org"),
    ] {
        assert_eq!(voice.correct(raw), expected, "{raw}");
    }
}

#[test]
fn one_launch_preserves_the_requested_browser_and_search() {
    use updraft_app::intent::plan;
    use updraft_protocol::Command;
    for (task, browser) in [
        (
            "Open Chrome and go to YouTube and search for jazz",
            "Google Chrome",
        ),
        ("Search YouTube for jazz in Safari", "Safari"),
        ("Use Firefox to search YouTube for jazz", "Firefox"),
        (
            "In Microsoft Edge, search YouTube for jazz",
            "Microsoft Edge",
        ),
    ] {
        let direct = plan(task).unwrap_or_else(|| panic!("{task}"));
        assert_eq!(direct.browser, Some(browser));
        assert_eq!(
            direct.command,
            Command::Url {
                url: "https://www.youtube.com/results?search_query=jazz".into()
            }
        );
    }
    for task in [
        "Open Chrome and open Calculator",
        "Open Safari and search YouTube for jazz then click the first result",
        "Use Chrome to open https://user:secret@example.com",
        "Use Chrome to search YouTube for jazz in Firefox",
    ] {
        assert!(plan(task).is_none(), "{task}");
    }
}

#[test]
fn only_complete_searches_get_a_shorter_pause() {
    use updraft_app::dictation::endpoint_hint;
    for task in [
        "go to YouTube",
        "open Chrome and go to YouTube",
        "search for flights to",
        "look up my notes",
        "find cats on YouTube",
        "https://example.org/?q=one%20two",
    ] {
        assert_eq!(endpoint_hint(task, false), None, "{task}");
    }
    for task in [
        "search Google Maps for Central Park",
        "In Safari, search YouTube for ocean waves",
        "look up solar eclipse on Wikipedia",
    ] {
        assert_eq!(
            endpoint_hint(task, false),
            Some(Duration::from_millis(500)),
            "{task}"
        );
    }
}

#[test]
fn spoken_context_across_sites() {
    use updraft_app::{dictation::Vocabulary, intent::with_memory, memory::TaskMemory};
    use updraft_protocol::Command;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("github-profiles.json"),
        r#"{"ocean book one":"oceanbook1"}"#,
    )
    .unwrap();
    let vocabulary = Vocabulary::load(dir.path());
    let now = Instant::now();
    let mut memory = TaskMemory::default();
    let research = vocabulary.correct("Go to youtube.com and look for trending fishing videos.");
    assert!(with_memory(&research, &memory, now).unwrap().is_none());
    let scoped = "https://github.com/search?q=Seadive%20user%3Aoceanbook1&type=repositories";
    let mine = "Go to GitHub and search for Sea Dive Under My Name.";
    assert!(with_memory(&vocabulary.correct(mine), &memory, now).is_err());
    for (raw, want) in [
        ("Go to page book.", "https://www.facebook.com"),
        ("Facebook", "https://www.facebook.com"),
        ("Page book", "https://www.facebook.com"),
        (
            "Go to my profile ocean, book one, and search for C Dive.",
            scoped,
        ),
        (
            "Go to youtube.com and look for fishing videos.",
            "https://www.youtube.com/results?search_query=fishing%20videos",
        ),
        (mine, scoped),
        (
            "Again, go to GitHub and search for C dive under my name",
            scoped,
        ),
        ("Go back to GitHub", scoped),
    ] {
        let task = vocabulary.correct(raw);
        let action = with_memory(&task, &memory, now)
            .unwrap()
            .unwrap_or_else(|| panic!("{task}"));
        let Command::Url { url } = action.command else {
            panic!()
        };
        assert_eq!(url, want);
        memory.remember(&task, &url, now);
    }
    for text in [
        "Search YouTube for page book",
        "Type C dive",
        "Go to page book one",
        "Open pagebook.example.org",
        "Search Google for C dive",
    ] {
        assert_eq!(vocabulary.correct(text), text);
    }
}
