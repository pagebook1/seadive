use super::*;

#[test]
fn owner_expires_and_cannot_survive_chrome_restart() {
    let mut owner = TrackedTab {
        created: true,
        launch: 1,
        window: 24,
        tab: 42,
        address: "https://example.com/".into(),
        updated: std::time::Instant::now(),
    };
    assert!(owner.valid(Some(1), false));
    assert!(!owner.valid(None, false));
    assert!(!owner.valid(Some(2), false));
    owner.created = false;
    assert!(!owner.valid(Some(1), false));
    assert!(owner.valid(Some(1), true));
    owner.created = true;
    owner.updated -= Duration::from_secs(901);
    assert!(!owner.valid(Some(1), false));
}

#[test]
fn only_confirmed_creation_or_reuse_grants_ownership() {
    assert_eq!(
        parse_chrome_reply(true, b"owned 24 42\n").unwrap(),
        ChromeReply::Tab(24, 42, true)
    );
    assert_eq!(
        parse_chrome_reply(true, b"matched 24 42\n").unwrap(),
        ChromeReply::Tab(24, 42, false)
    );
    assert_eq!(
        parse_chrome_reply(true, b"skip\n").unwrap(),
        ChromeReply::Skipped
    );
    for reply in [b"owned 10".as_slice(), b"owned 10 ?", b"", b"skip\nsent\n"] {
        assert!(parse_chrome_reply(true, reply).is_err());
    }
    assert!(parse_chrome_reply(false, b"skip\n").is_err());
}

#[test]
fn allows_same_site_navigation_but_rechecks_exact_url_before_write() {
    let handlers = CHROME_SCRIPT.split_once("on run argv").unwrap().0;
    assert!(!handlers.contains("tell application"));
    let output = ProcessCommand::new("/usr/bin/osascript")
        .args(["-e", &format!(r#"{handlers}
set original to "https://example.com/A?q=abc"
return {{matchesSite(original, "https://example.com/path", false), matchesSite("https://charts.youtube.com/", "https://www.youtube.com/watch", true), matchesSite("https://evilyoutube.com/", "https://youtube.com/", true), matchesSite("https://example.org/", original, false), unchanged(original, original), unchanged(original, "https://example.com/a?q=abc"), unchanged(original, "https://example.com/A?q=def")}}"#)])
        .output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        output.stdout,
        b"true, true, false, false, true, false, false\n"
    );
}
