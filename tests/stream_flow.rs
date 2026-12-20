// Included in claude::tests to share the local CLI fixture.
#[tokio::test]
async fn result_only_commands_are_recovered_once_per_turn() {
    let dir = tempfile::TempDir::new().unwrap();
    let script = r#"#!/bin/sh
IFS= read -r line
printf '%s\n' '{"type":"assistant","message":{"content":[{"type":"text","text":"click 1 2"}]}}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"click 1 2"}'
IFS= read -r line
printf '%s\n' '{"type":"assistant","message":{"content":[{"type":"thinking","thinking":"press 6"}]}}'
printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"result":"press 4\nwait 10"}'
IFS= read -r line
printf '%s\n' '{"type":"result","is_error":false,"result":"Here is an example:\nclick 5 6"}'
IFS= read -r line
printf '%s\n' '{"type":"result","is_error":false,"result":"click missing\nkey return"}'
IFS= read -r line
printf '%s\n' '{"type":"result","is_error":false,"result":"done \"A title\nclick 2 3\""}'
"#;
    let session = ClaudeSession::with_binary(write_stub_script(dir.path(), "stub", script));
    for expected in [
        vec!["click 1 2"],
        vec!["press 4", "wait 10"],
        vec![],
        vec![],
        vec![r#"done "A title\nclick 2 3""#],
    ] {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        session
            .run_turn(
                sample_turn_request(),
                tx,
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        let mut actual = Vec::new();
        while let Ok(line) = rx.try_recv() {
            actual.push(line);
        }
        assert_eq!(actual, expected);
    }
    session.close().await;
}

#[test]
fn result_errors_and_oversize_payloads_never_become_commands() {
    for event in [
        json!({"type":"result","subtype":"error","is_error":false,"result":"press 1"}),
        json!({"type":"result","subtype":"success","is_error":true,"result":"press 1"}),
        json!({"type":"result","is_error":"false","result":"press 1"}),
        json!({"type":"result","result":"press 1"}),
    ] {
        assert!(matches!(
            parse_stream_json_line(&event.to_string()),
            StreamLine::ResultError(_)
        ));
    }
    let event = json!({"type":"result","is_error":false,"result": format!("{}\npress 1", "x".repeat(MAX_SPLITTER_BUF_BYTES))});
    assert_eq!(
        parse_stream_json_line(&event.to_string()),
        StreamLine::ResultOk(None)
    );
}

#[test]
fn cancelled_result_is_discarded() {
    for interrupted in [true, false] {
        let stop = CancellationToken::new();
        let interrupt = CancellationToken::new();
        if interrupted {
            interrupt.cancel();
        } else {
            stop.cancel();
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        forward_result("click 1 2", &tx, &stop, &interrupt);
        assert!(rx.try_recv().is_err());
    }
}
