use std::process::Command;

#[tokio::test]
async fn rejects_unsafe_destinations_before_automation() {
    for url in [
        "javascript:alert(1)",
        "http://example.com",
        "https://a\nb",
        "https://a\\b",
    ] {
        assert!(updraft_os::navigate_chrome(url, true).await.is_err());
    }
}

#[test]
fn isolated_chrome_tab_policy() {
    // Execute only the pure Foundation handlers. Never send Apple events to a browser.
    let handlers = include_str!("../crates/os-mac/src/executor.rs")
        .split_once("const CHROME_SCRIPT: &str = r#\"")
        .unwrap()
        .1
        .split_once("on run argv")
        .unwrap()
        .0;
    assert!(!handlers.contains("tell application"));
    let script = format!(
        r#"{handlers}
set dest to "https://example.com/search?q=hello"
return {{eligible("chrome://newtab/", dest, false), eligible("about:blank", dest, false), ¬
    eligible("https://EXAMPLE.com/path", dest, false), eligible("https://other.org/", dest, true), ¬
    eligible("https://example.com.evil.org", dest, false), eligible("https://other.org/", dest, false), ¬
    eligible("chrome://settings/", dest, true), eligible("file:///a", dest, true), ¬
    eligible("https://example.com@evil.org/", dest, true), eligible("about:blank", "javascript:x", true)}}"#
    );
    let output = Command::new("/usr/bin/osascript")
        .args(["-e", &script])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "true, true, true, true, false, false, false, false, false, false"
    );
}
