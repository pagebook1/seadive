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

// Offline contract for the instructions sent to Claude. Live model choices vary.
#[test]
fn planner_prompt_distinguishes_execution_from_advice_and_requires_evidence() {
    for rule in [
        "take the next safe step",
        "brainstorming or advice only",
        "distinct fourth design",
        "preserve the originals",
        "controls in the same tab",
        "Verify search results match the query",
        "trend list or ranking",
        "Report only observed progress",
        "Use `ask` only for a real blocker",
        "Never ask again",
        "Always emit a `say` line immediately before",
    ] {
        assert!(
            updraft_protocol::SYSTEM_PROMPT.contains(rule),
            "missing planner guidance: {rule}"
        );
    }
}

#[tokio::test]
async fn creative_execution_needs_an_action_and_a_fresh_view() {
    let runner = Arc::new(FakeTurnRunner::new(vec![
        FakeTurn::Lines(vec![r#"done "You can duplicate the third card.""#.into()]),
        FakeTurn::Lines(vec!["press 4".into(), r#"done "Duplicated""#.into()]),
        FakeTurn::Lines(vec![r#"done "Four cards visible""#.into()]),
    ]));
    let exec = Arc::new(FakeExecutor::new());
    let mut agent = Agent::with_runner(
        AgentConfig::default(),
        Arc::new(FakeScreen),
        exec.clone(),
        Arc::new(FakeGate::new(true)),
        runner.clone(),
    );
    agent.pre_step_delay = Duration::ZERO;
    let (tx, _rx) = mpsc::unbounded_channel();
    let result = agent
        .run(
            "I have three designs. Create another variation",
            tx,
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(result, "Four cards visible");
    assert_eq!(exec.commands(), vec![Command::Press { id: 4 }]);
    assert_eq!(runner.seen().len(), 3);
    assert!(design_edit("Could you create another design variation?"));
    assert!(!design_edit("How do I create a fourth design?"));
    assert!(!design_edit("Brainstorm a variation I can make"));
}

#[tokio::test]
async fn advice_cannot_finish_an_edit_after_retry() {
    let runner = Arc::new(FakeTurnRunner::new(
        (0..2)
            .map(|_| FakeTurn::Lines(vec![r#"done "Use duplicate""#.into()]))
            .collect(),
    ));
    let agent = Agent::with_runner(
        AgentConfig::default(),
        Arc::new(FakeScreen),
        Arc::new(FakeExecutor::new()),
        Arc::new(FakeGate::new(true)),
        runner.clone(),
    );
    let (tx, _rx) = mpsc::unbounded_channel();
    assert!(agent
        .run("Create a design variation", tx, CancellationToken::new())
        .await
        .is_err());
    assert_eq!(runner.seen().len(), 2);
}

#[tokio::test]
async fn verify_trending_and_stop_keys_after_an_unsupported_click() {
    for (task, first, expected) in [
        (
            "Look for the trending videos on YouTube and check the chart",
            vec![
                r#"url "https://www.youtube.com/feed/trending""#,
                "wait 5000",
                r#"done "too early""#,
            ],
            vec![Command::Url {
                url: TRENDING.into(),
            }],
        ),
        (
            "Edit the fourth poster",
            vec!["triple_click 340 186", "key cmd+a", r#"type "wrong field""#],
            vec![],
        ),
    ] {
        let runner = Arc::new(FakeTurnRunner::new(vec![
            FakeTurn::Lines(first.into_iter().map(str::to_owned).collect()),
            FakeTurn::Lines(vec![r#"done "checked""#.into()]),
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
            agent.run(task, tx, CancellationToken::new()).await.unwrap(),
            "checked"
        );
        assert_eq!(runner.seen().len(), 2);
        assert_eq!(exec.commands(), expected);
    }
}

#[test]
fn preserve_literal_and_unrelated_links() {
    for url in [
        "https://www.youtube.com/feed/trending",
        "https://charts.youtube.com",
        "https://example.org/feed/trending",
    ] {
        let cmd = Command::Url { url: url.into() };
        assert_eq!(
            resolve_destination(cmd.clone(), &format!("Open {url}")),
            cmd
        );
        assert_eq!(resolve_destination(cmd.clone(), "Open a video"), cmd);
    }
}
