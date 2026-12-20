use super::{check_sign_in, SignIn};
use std::os::unix::fs::PermissionsExt;

#[tokio::test]
async fn status_requires_a_successful_login_but_accepts_signed_out_on_exit_one() {
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("claude");
    assert_eq!(check_sign_in(&bin).await, SignIn::Missing);

    let account = r#"{"loggedIn":true,"authMethod":"claude.ai"}"#;
    for (json, code, expected) in [
        (account, 0, SignIn::ClaudeAccount),
        (account, 1, SignIn::Unknown),
        (r#"{"loggedIn":false}"#, 1, SignIn::SignedOut),
        (
            r#"{"loggedIn":true,"authMethod":"apiKey"}"#,
            0,
            SignIn::ApiKey,
        ),
        ("unavailable", 1, SignIn::Unknown),
    ] {
        let script = format!(
            r#"#!/bin/sh
[ "$*" = "--setting-sources project auth status --json" ] || exit 2
if env | grep -q '^ANTHROPIC_'; then exit 2; fi
echo '{json}'
exit {code}
"#
        );
        std::fs::write(&bin, script).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(check_sign_in(&bin).await, expected);
    }
}

#[test]
fn setup_receives_distinct_status_labels() {
    for (state, label) in [
        (SignIn::Missing, "missing"),
        (SignIn::SignedOut, "signed_out"),
        (SignIn::ClaudeAccount, "claude_account"),
        (SignIn::ApiKey, "api_key"),
        (SignIn::Unknown, "unknown"),
    ] {
        assert_eq!(serde_json::to_value(state).unwrap(), label);
    }
}
