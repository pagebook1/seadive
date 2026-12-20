// Included in the agent's test module to share its in-memory screen and runner.
#[test]
fn non_pointer_input_waits_only_for_focus_and_the_remaining_gap() {
    let key = Command::Key {
        combo: "tab".into(),
    };
    let elapsed = Duration::from_millis(40);
    let delay = PRE_STEP_DELAY;
    assert_eq!(action_delay(&key, false, None, delay), Duration::ZERO);
    assert_eq!(
        action_delay(&key, false, Some(elapsed), delay),
        delay - elapsed
    );
    assert_eq!(
        action_delay(&key, false, Some(delay), delay),
        Duration::ZERO
    );
    assert_eq!(action_delay(&key, true, None, delay), delay);
    assert_eq!(
        action_delay(&Command::Click { x: 1, y: 2 }, false, None, delay),
        delay
    );
}

#[tokio::test]
async fn launch_discards_stale_input_and_done_even_after_a_wait() {
    for launch in ["open \"Notes\"", "url \"https://example.org\""] {
        let runner = Arc::new(FakeTurnRunner::new(vec![
            FakeTurn::Lines(vec![
                launch.into(),
                "wait 1".into(),
                "type \"wrong target\"".into(),
                "done \"premature\"".into(),
            ]),
            FakeTurn::Lines(vec!["press 5".into(), "done \"verified\"".into()]),
        ]));
        let exec = Arc::new(FakeExecutor::new());
        let agent = Agent::with_runner(
            AgentConfig::default(),
            Arc::new(FakeScreen),
            exec.clone(),
            Arc::new(FakeGate::new(true)),
            runner.clone(),
        );
        let (tx, _rx) = mpsc::unbounded_channel();
        assert_eq!(
            agent
                .run("find", tx, CancellationToken::new())
                .await
                .unwrap(),
            "verified"
        );
        assert_eq!(
            exec.commands(),
            vec![
                updraft_protocol::parse_line(launch).unwrap(),
                Command::Press { id: 5 }
            ]
        );
        assert_eq!(runner.seen()[1].reminder.as_deref(), Some(REFRESH_REMINDER));
    }
}

#[tokio::test]
async fn batch_limit_stops_old_commands_and_preserves_confirmation() {
    let mut commands = vec!["key tab".to_string(); MAX_BATCH_COMMANDS as usize - 1];
    commands.extend([
        "say \"delete draft\"".into(),
        "press 1".into(),
        "done \"oops\"".into(),
    ]);
    let runner = Arc::new(FakeTurnRunner::new(vec![
        FakeTurn::Lines(commands),
        FakeTurn::Lines(vec!["press 2".into(), "done \"verified\"".into()]),
    ]));
    let exec = Arc::new(FakeExecutor::new());
    let gate = Arc::new(FakeGate::new(true));
    let mut agent = Agent::with_runner(
        AgentConfig::default(),
        Arc::new(FakeScreen),
        exec.clone(),
        gate.clone(),
        runner.clone(),
    );
    agent.pre_step_delay = Duration::ZERO;
    let (tx, _rx) = mpsc::unbounded_channel();
    assert_eq!(
        agent
            .run("test", tx, CancellationToken::new())
            .await
            .unwrap(),
        "verified"
    );
    assert_eq!(runner.seen()[1].history.len(), MAX_BATCH_COMMANDS as usize);
    assert_eq!(exec.commands().len(), MAX_BATCH_COMMANDS as usize);
    assert_eq!(exec.commands().last(), Some(&Command::Press { id: 2 }));
    assert_eq!(gate.call_count(), 1);
}
