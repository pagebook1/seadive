// Opt-in smoke test. All input goes to an in-memory state machine. No browser,
// keyboard, microphone, credentials, shell or remote server are controlled.
#[tokio::test]
#[ignore = "uses the signed-in Claude Code planner with synthetic screen data"]
async fn workbench_replay_via_cli() {
    use base64::Engine;
    use std::sync::atomic::AtomicUsize;

    struct Replica(AtomicUsize);
    #[async_trait]
    impl Screen for Replica {
        async fn capture(&self) -> anyhow::Result<Frame> {
            let ui = match self.0.load(std::sync::atomic::Ordering::SeqCst) {
                0 => "Notes. Selected text: echo sea-check-42. Chrome Workbench is already open in the background.",
                1 => "Chrome Workbench. Connected to offline simulator. 1: terminal input, empty, focused. Prompt $",
                2 => "Chrome Workbench. Connected to offline simulator. 1: terminal input, focused. $ echo sea-check-42 (awaiting Return)",
                _ => "Chrome Workbench. $ echo sea-check-42\nsea-check-42\nexit 0\n$",
            };
            Ok(Frame {
                image: base64::engine::general_purpose::STANDARD.decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")?,
                width: 1, height: 1, media_type: "image/png".into(), ui: Some(ui.into()),
            })
        }
    }
    #[async_trait]
    impl Executor for Replica {
        async fn run(&self, action: &Command, _: &Frame) -> anyhow::Result<()> {
            use std::sync::atomic::Ordering::SeqCst;
            let stage = self.0.load(SeqCst);
            let next = match (stage, action) {
                (0, Command::Open { app }) if app.eq_ignore_ascii_case("chrome workbench") => 1,
                (1, Command::Press { id: 1 }) => 1,
                (1, Command::Type { text }) if text == "echo sea-check-42" => 2,
                (1, Command::Type { text }) if text == "echo sea-check-42\n" => 3,
                (2, Command::Key { combo }) if matches!(combo.as_str(), "return" | "enter") => 3,
                _ => anyhow::bail!("Action does not match the offline simulator state"),
            };
            self.0.store(next, SeqCst);
            Ok(())
        }
    }
    let replica = Arc::new(Replica(AtomicUsize::new(0)));
    let agent = Agent::new(AgentConfig { max_turns: 7, ..Default::default() },
        replica.clone(), replica.clone(), Arc::new(FakeGate::new(false)));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let outcome = agent.run("Run this selected command on the existing Chrome Workbench terminal and verify the output.", tx, CancellationToken::new()).await;
    while let Ok(event) = rx.try_recv() {
        if let AgentEvent::Step { status: StepStatus::Done, cmd, .. } = event {
            eprintln!("Simulated only: {cmd:?}");
        }
    }
    let output = outcome.unwrap();
    assert_eq!(replica.0.load(std::sync::atomic::Ordering::SeqCst), 3, "{output}");
    assert!(output.contains("sea-check-42"), "{output}");
}
