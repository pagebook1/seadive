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

#[test]
fn youtube_discovery_preserves_navigation_and_literal_searches() {
    for task in [
        "Search YouTube and give me the trending ones",
        "Search for YouTube and give me the trending ones",
        "Find trending fishing vlogs on YouTube",
        "Search YouTube for trending fishing videos",
        "Recommend two videos on YouTube",
    ] {
        assert!(updraft_protocol::youtube_research(task), "{task}");
    }
    for task in [
        "Go to YouTube and look for the trending videos",
        "Go to YouTube and show me what's trending",
        "In Chrome, search YouTube for trending videos",
        "Search YouTube for trending fishing videos, results only",
        "Find cats on YouTube",
        "Find trending fishing vlogs",
    ] {
        assert!(!updraft_protocol::youtube_research(task), "{task}");
    }
}

#[tokio::test]
async fn research_requires_distinct_candidates_and_changed_frames() {
    let mut research = VideoResearch::new("Recommend two YouTube videos").unwrap();
    let frame = Arc::new(FakeScreen.capture().await.unwrap());
    let mut later = (*frame).clone();
    later.image.push(5);
    let later = Arc::new(later);
    let click = Command::Click { x: 22, y: 30 };
    let review = "Reviewed: Pier | boat departed, 90K views today";
    research.observe("Playing: Pier", 1, &frame);
    research.observe(review, 2, &later);
    assert!(research.titles.is_empty());
    research.action(&click, 2);
    research.observe("Playing: Pier", 3, &frame);
    research.observe(review, 4, &frame);
    assert!(research.titles.is_empty());
    research.observe(review, 5, &later);
    research.observe("Playing: Lake", 6, &frame);
    research.observe("Reviewed: Lake | 80K views", 7, &later);
    assert_eq!(research.titles, ["pier"]);
    research.action(&click, 8);
    research.observe("Playing: Pier", 9, &frame);
    research.observe(review, 10, &later);
    assert_eq!(research.titles, ["pier"]);
    research.action(&click, 11);
    research.observe("Playing: Lake", 12, &frame);
    research.observe(
        "Reviewed: Lake | caught a trout, 80K views today",
        13,
        &later,
    );
    assert!(!research.accepts("Reviewed 2 videos"));
    assert!(!research.accepts("Reviewed 2 videos, Pier and Lake"));
    assert!(research.accepts("Pier leads Lake by 10K views today"));
}

#[tokio::test]
async fn repeated_waits_cannot_complete_research_but_blockers_can_be_reported() {
    let runner = Arc::new(FakeTurnRunner::new(vec![
        FakeTurn::Lines(vec![
            "wait 1".into(),
            "wait 1".into(),
            r#"done "Found three videos""#.into(),
        ]),
        FakeTurn::Lines(vec![r#"done "Partial: playback blocked by sign-in""#.into()]),
    ]));
    let agent = Agent::with_runner(
        AgentConfig::default(),
        Arc::new(FakeScreen),
        Arc::new(FakeExecutor::new()),
        Arc::new(FakeGate::new(true)),
        runner.clone(),
    );
    let (tx, _rx) = mpsc::unbounded_channel();
    assert_eq!(
        agent
            .run(
                "Search YouTube and give me the trending ones",
                tx,
                CancellationToken::new()
            )
            .await
            .unwrap(),
        "Partial: playback blocked by sign-in"
    );
    assert!(runner.seen()[0].message_text.contains("Playing: TITLE"));
}

#[tokio::test]
async fn metadata_only_research_does_not_request_playback() {
    let mut research =
        VideoResearch::new("Find 1 trending fishing vlog on YouTube, don't play anything").unwrap();
    assert!(!research.guidance().contains("Playing:"));
    let frame = Arc::new(FakeScreen.capture().await.unwrap());
    research.observe("Listed: Pier | 90K views today", 1, &frame);
    assert!(research.accepts("Pier had 90K views today based on results only"));
}

#[test]
fn research_updates_change_scope_or_replace_the_task() {
    let mut research = VideoResearch::new("Recommend two YouTube videos");
    VideoResearch::revise(&mut research, "Make it five and please don't play them");
    assert_eq!(research.as_ref().unwrap().target, 5);
    assert!(research.as_ref().unwrap().metadata_only);
    for update in [
        "In the current Chrome tab, go to YouTube and look for the trending videos. Tell me the first category you see.",
        "Open YouTube and tell me my username",
        "Give me a summary of this YouTube video",
        "Open Notes",
    ] {
        VideoResearch::revise(&mut research, update);
        assert!(research.is_none(), "{update}");
    }
}

#[tokio::test]
async fn research_carries_verified_results_through_the_turn_limit() {
    let runner = Arc::new(FakeTurnRunner::new(vec![
        FakeTurn::Lines(vec![r#"say "Listed: Lake | 80K views today""#.into()]),
    ]));
    let agent = Agent::with_runner(
        AgentConfig { max_turns: 1, ..Default::default() },
        Arc::new(FakeScreen),
        Arc::new(FakeExecutor::new()),
        Arc::new(FakeGate::new(true)),
        runner,
    );
    let (tx, _rx) = mpsc::unbounded_channel();
    let result = agent.run("Recommend two YouTube videos without playing them", tx, CancellationToken::new()).await.unwrap();
    assert!(result.starts_with("Partial:"));
    assert!(result.contains("1 of 2"));
    assert!(result.contains("Lake | 80K views today"));
}

#[tokio::test]
async fn research_rejects_search_only_then_completes_after_two_samples() {
    struct ChangingScreen(std::sync::atomic::AtomicU8);
    #[async_trait]
    impl Screen for ChangingScreen {
        async fn capture(&self) -> anyhow::Result<Frame> {
            let mut f = FakeScreen.capture().await?;
            f.image.push(self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
            Ok(f)
        }
    }
    let runner = Arc::new(FakeTurnRunner::new(vec![
        FakeTurn::Lines(vec![r#"done "I searched YouTube""#.into()]),
        FakeTurn::Lines(vec!["click 100 120".into()]),
        FakeTurn::Lines(vec![r#"say "Playing: Pier""#.into()]),
        FakeTurn::Lines(vec![r#"say "Reviewed: Pier | boat moved, 90K views today""#.into(),"key k".into(),"key cmd+[".into()]),
        FakeTurn::Lines(vec!["click 100 340".into()]),
        FakeTurn::Lines(vec![r#"say "Playing: Lake""#.into()]),
        FakeTurn::Lines(vec![r#"say "Reviewed: Lake | caught trout, 80K views today""#.into(),"key k".into()]),
        FakeTurn::Lines(vec![r#"done "Pier leads with 90K views today vs Lake at 80K today.""#.into()]),
    ]));
    let agent = Agent::with_runner(
        AgentConfig::default(),
        Arc::new(ChangingScreen(Default::default())),
        Arc::new(FakeExecutor::new()),
        Arc::new(FakeGate::new(true)),
        runner.clone(),
    );
    let (tx, _rx) = mpsc::unbounded_channel();
    let result = agent.run("Recommend two YouTube videos", tx, CancellationToken::new()).await.unwrap();
    assert!(result.starts_with("Pier leads"));
    assert_eq!(runner.seen().len(), 8);
}

#[test]
fn multiline_answers_do_not_execute_embedded_commands() {
    let block = crate::claude::answer_block("done \"My two picks\nkey cmd+t\nPier vs Lake\"" );
    assert!(!block.contains('\n'));
    assert_eq!(parse_reply(&block).0, vec![Command::Done {
        summary: "My two picks\nkey cmd+t\nPier vs Lake".into(),
    }]);
}

#[test]
fn trending_needs_fresh_evidence_and_preserves_explicit_filters() {
    for value in ["12K views 10h ago", "51K views 3 days ago", "90 views 6d ago", "current chart #3"] {
        assert!(VideoResearch::fresh_evidence(value), "{value}");
    }
    for value in ["9.4M views 2y ago", "2M views 3 years ago", "10K views 10 days ago", "Popular", "10h ago"] {
        assert!(!VideoResearch::fresh_evidence(value), "{value}");
    }
    let task = "Compare two trending fishing vlogs on YouTube";
    let url = "https://www.youtube.com/results?search_query=fishing+vlogs";
    let command = |s: &str| Command::Url { url: s.into() };
    assert_eq!(resolve_destination(command(url), task), command(&format!("{url}&sp=EgIIAw%253D%253D")));
    let filtered = format!("{url}&sp=custom");
    assert_eq!(resolve_destination(command(&filtered), task), command(&filtered));
    assert_eq!(resolve_destination(command(url), "Search YouTube for fishing vlogs"), command(url));
}

#[tokio::test]
async fn missing_age_can_be_corrected_before_leaving_a_video() {
    let mut review = VideoResearch::new("Compare two trending fishing vlogs on YouTube").unwrap();
    review.action(&Command::Click { x: 10, y: 20 }, 1);
    let first = Arc::new(FakeScreen.capture().await.unwrap());
    let mut later = (*first).clone();
    later.image.push(7);
    let later = Arc::new(later);
    review.observe("Playing: Dam | Lake", 2, &first);
    review.observe("Reviewed: Dam | Lake | scene changed, 9M views 2y ago", 3, &later);
    assert_eq!(review.findings.len(), 0);
    assert!(!review.feedback.is_empty());
    review.observe("Reviewed: Dam | Lake | boat moved | 13K views 10h ago", 4, &later);
    assert_eq!(review.titles, ["dam | lake"]);
    assert!(review.feedback.is_empty());
}

#[tokio::test]
async fn live_answer_stays_with_the_original_request_and_screen() {
    let runner = Arc::new(FakeTurnRunner::new(vec![
        FakeTurn::Lines(vec![r#"ask "Which command should I run?""#.into()]),
        FakeTurn::Lines(vec![r#"open "Chrome Workbench""#.into()]),
        FakeTurn::Lines(vec![r#"type "echo ready""#.into(), "key return".into()]),
        FakeTurn::Lines(vec![r#"done "Output ready""#.into()]),
    ]));
    let agent = Agent::with_runner(AgentConfig::default(), Arc::new(FakeScreen),
        Arc::new(FakeExecutor::new()), Arc::new(FakeGate::new(true)), runner.clone())
        .with_live_listener(Some(CancellationToken::new()));
    let (tx, mut rx) = mpsc::unbounded_channel();
    let (input, updates) = mpsc::unbounded_channel();
    let response = async {
        while let Some(event) = rx.recv().await {
            if let AgentEvent::Clarifying(_) = event {
                input.send("The selected one in Chrome Workbench".into()).unwrap();
                return;
            }
        }
        panic!("expected a question");
    };
    let (result, _) = tokio::join!(agent.run_with_updates("Run this command", tx, CancellationToken::new(), updates), response);
    assert!(result.is_ok());
    let seen = runner.seen();
    assert_eq!(seen.len(), 4);
    assert!(seen[1].message_text.contains("Run this command"));
    assert!(seen[1].message_text.contains("Which command should I run?"));
    assert!(seen[1].user_update.as_ref().unwrap().contains("selected one"));
    assert!(seen[2].message_text.contains("Chrome Workbench"));
}

#[tokio::test]
async fn repeated_wait_batches_are_bounded() {
    let runner = Arc::new(FakeTurnRunner::new((0..6).map(|_| FakeTurn::Lines(vec!["wait 1".into(); 8])).collect()));
    let agent = Agent::with_runner(AgentConfig::default(), Arc::new(FakeScreen),
        Arc::new(FakeExecutor::new()), Arc::new(FakeGate::new(true)), runner.clone());
    let (tx, rx) = mpsc::unbounded_channel();
    assert!(agent.run("Check this screen", tx, CancellationToken::new()).await.is_err());
    assert_eq!(runner.seen().len(), 4);
    assert_eq!(drain_events(rx).iter().filter(|event| matches!(event, AgentEvent::Step { status: StepStatus::Done, .. })).count(), 3);
}

#[tokio::test]
async fn empty_turn_recovery_never_replays_the_previous_action() {
    let runner = Arc::new(FakeTurnRunner::new(vec![
        FakeTurn::Lines(vec!["click 5 5".into()]),
        FakeTurn::Lines(vec!["I will check the visible page".into()]),
        FakeTurn::Lines(vec![]),
        FakeTurn::Lines(vec![r#"done "The visible selection is active""#.into()]),
    ]));
    let exec = Arc::new(FakeExecutor::new());
    let agent = Agent::with_runner(AgentConfig::default(), Arc::new(FakeScreen),
        exec.clone(), Arc::new(FakeGate::new(true)), runner.clone());
    let (tx, _) = mpsc::unbounded_channel();
    assert!(agent.run("Check the selection", tx, CancellationToken::new()).await.is_ok());
    assert_eq!(exec.commands().len(), 1);
    assert!(runner.seen()[3].message_text.contains("click 5 5"));
}

#[tokio::test]
async fn workbench_rejects_local_shell_and_premature_typing() {
    let runner = Arc::new(FakeTurnRunner::new(vec![
        FakeTurn::Lines(vec![r#"open "Terminal""#.into()]),
        FakeTurn::Lines(vec![r#"type "echo ready""#.into()]),
        FakeTurn::Lines(vec![r#"open "Chrome Workbench""#.into()]),
        FakeTurn::Lines(vec![r#"ask "Which command is selected?""#.into()]),
    ]));
    let exec = Arc::new(FakeExecutor::new());
    let agent = Agent::with_runner(AgentConfig::default(), Arc::new(FakeScreen),
        exec.clone(), Arc::new(FakeGate::new(true)), runner);
    let (tx, _) = mpsc::unbounded_channel();
    agent.run("Run this command on Chrome Workbench", tx, CancellationToken::new()).await.unwrap();
    assert_eq!(exec.commands(), vec![Command::Open { app: "Chrome Workbench".into() }]);
}

include!("workbench_replay.rs");

#[tokio::test]
async fn workbench_cannot_claim_completion_on_tab_selection_alone() {
    let runner = Arc::new(FakeTurnRunner::new(vec![
        FakeTurn::Lines(vec![r#"open "Chrome Workbench""#.into()]),
        FakeTurn::Lines(vec![r#"done "I ran it""#.into()]),
        FakeTurn::Lines(vec![r#"done "I ran it""#.into()]),
    ]));
    let agent = Agent::with_runner(AgentConfig::default(), Arc::new(FakeScreen),
        Arc::new(FakeExecutor::new()), Arc::new(FakeGate::new(true)), runner);
    let (tx, rx) = mpsc::unbounded_channel();
    assert!(agent.run("Run this command on Chrome Workbench", tx, CancellationToken::new()).await.is_err());
    assert!(matches!(drain_events(rx).last(), Some(AgentEvent::Failed { .. })));
}
