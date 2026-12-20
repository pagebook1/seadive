use super::*;

#[test]
fn fragments_join_only_on_complete_final() {
    let now = Instant::now();
    for (head, tail) in [
        ("I want you", "to open Notes"),
        ("It's on the", "desktop"),
        ("What I wanted to do is.", "check the weather"),
        ("I have an instance and I want you to", "inspect its logs"),
        ("write an email to", "Sam"),
        ("go to GitHub and search for", "Rust"),
    ] {
        let mut s = LiveSession::new(now);
        s.on_partial(head, now);
        assert_eq!(s.tick(now + LIVE_SETTLE, false), None);
        assert_eq!(s.on_final(head, now + LIVE_SETTLE, false), None);
        s.on_partial(tail, now + LIVE_SETTLE);
        assert_eq!(s.tick(now + LIVE_SETTLE * 2, false), None);
        let full = format!("{} {tail}", head.trim_end_matches('.'));
        assert_eq!(
            s.on_final(tail, now + LIVE_SETTLE * 2, false),
            Some(LiveAction::StartTask(full))
        );
    }
}

#[test]
fn execution_waits_for_final_and_corrections_replace_pending_speech() {
    let now = Instant::now();
    for task in [
        "run the script",
        "send the email",
        "delete old logs",
        "check the logs and deploy",
    ] {
        let mut s = LiveSession::new(now);
        s.on_partial(task, now);
        assert_eq!(s.tick(now + LIVE_SETTLE, false), None);
        assert_eq!(s.on_final("I want you", now + LIVE_SETTLE, false), None);
        assert_eq!(
            s.on_final("Actually, open Notes", now + LIVE_SETTLE, false),
            Some(LiveAction::StartTask("Actually, open Notes".into()))
        );
    }
}

#[test]
fn cancellation_discards_fragments_and_updates_are_joined() {
    let now = Instant::now();
    let mut s = LiveSession::new(now);
    assert_eq!(s.on_final("I want you", now, false), None);
    assert_eq!(s.on_final("stop", now, false), None);
    assert_eq!(
        s.on_final("open Notes", now, false),
        Some(LiveAction::StartTask("open Notes".into()))
    );
    assert_eq!(s.on_final("It's on the", now, true), None);
    assert_eq!(
        s.on_final("desktop", now, true),
        Some(LiveAction::SendUpdate {
            text: "It's on the desktop".into(),
            fallback: "It's on the desktop".into()
        })
    );
}
