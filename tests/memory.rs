use std::time::{Duration, Instant};
use updraft_app::{intent, memory::TaskMemory};
use updraft_protocol::Command;

fn run(memory: &mut TaskMemory, task: &str, now: Instant) -> String {
    let rewrite = memory.resolve(task, now);
    let plan = intent::plan(rewrite.as_deref().unwrap_or(task)).unwrap();
    let Command::Url { url } = plan.command else {
        panic!("expected a URL for {task}");
    };
    memory.remember(task, &url, now);
    url
}

#[test]
fn explicit_owner_survives_intervening_tasks() {
    let mut memory = TaskMemory::default();
    let now = Instant::now();
    let first = run(
        &mut memory,
        "Go to my profile, exampleuser1 and search for Ocean View.",
        now,
    );
    assert_eq!(
        first,
        "https://github.com/search?q=Ocean%20View%20user%3Aexampleuser1&type=repositories"
    );
    let second = run(&mut memory, "search YouTube for whales", now);
    assert_eq!(run(&mut memory, "do that again", now), second);
    assert_eq!(run(&mut memory, "go back to GitHub", now), first);
    assert_eq!(run(&mut memory, "return to YouTube", now), second);
    assert_eq!(
        run(
            &mut memory,
            "go to GitHub and search for Coral under my name",
            now
        ),
        "https://github.com/search?q=Coral%20user%3Aexampleuser1&type=repositories"
    );
}

#[test]
fn learning_is_explicit_and_requires_success() {
    let mut memory = TaskMemory::default();
    let now = Instant::now();
    let query = "search GitHub for Ocean under my name";
    let task = "my GitHub profile is @example-user";
    assert_eq!(
        memory.resolve(task, now).unwrap(),
        "open https://github.com/example-user"
    );
    assert_eq!(memory.resolve(query, now), None);
    run(&mut memory, "open GitHub someone/else", now);
    run(&mut memory, "search GitHub for user:unrelated", now);
    assert_eq!(memory.resolve(query, now), None);
    run(&mut memory, task, now);
    run(&mut memory, "open GitHub someone/else", now);
    assert_eq!(
        run(&mut memory, "open my GitHub profile", now),
        "https://github.com/example-user"
    );
    run(&mut memory, "open my GitHub profile another-user", now);
    assert!(run(&mut memory, query, now).contains("user%3Aanother-user&"));
}

#[test]
fn expiration_and_clearing() {
    let now = Instant::now();
    let mut memory = TaskMemory::default();
    run(&mut memory, "open my GitHub profile example-user", now);
    let later = now + Duration::from_secs(900);
    run(&mut memory, "search Wikipedia for tides", later);
    assert!(memory.resolve("go back to GitHub", later).is_none());
    assert!(memory.resolve("open my GitHub profile", later).is_none());
    assert!(memory.resolve("do it again", later).is_some());
    memory.clear();
    assert!(memory.resolve("do it again", later).is_none());
}

#[test]
fn no_arbitrary_links_or_ambiguous_requests() {
    let now = Instant::now();
    let mut memory = TaskMemory::default();
    for url in [
        "https://example.org/delete",
        "https://github.com/logout",
        "https://github.com/search?q=hello&token=private",
        "https://github.com/search?q=secret%3Dvalue",
        "https://github.com/settings/profile",
        "https://github.com@other.org",
        "https://example.org/#access_token=value",
    ] {
        memory.remember(&format!("open {url}"), url, now);
        assert_eq!(memory.resolve("do that again", now), None, "{url}");
    }
    run(&mut memory, "open my GitHub profile example-user", now);
    for task in [
        "go back to GitHub and delete it",
        "my GitHub profile is ../settings",
        "open my GitHub profile logout",
        "open my GitHub profile and send a message",
        "search GitHub for my password under my name",
        "search GitHub for owner:other under my name",
        "search GitHub for Ocean and delete it under my name",
        "search YouTube for Ocean under my name",
        "type open my GitHub profile someone",
    ] {
        assert_eq!(memory.resolve(task, now), None, "{task}");
    }
}

#[test]
fn incomplete_references_need_clarification() {
    let now = Instant::now();
    let mut memory = TaskMemory::default();
    for task in [
        "go to GitHub and search for Ocean under my name",
        "open my GitHub profile",
        "go back to YouTube",
        "do it again",
    ] {
        assert!(TaskMemory::needs_context(task));
        assert!(memory.resolve(task, now).is_none());
    }
    for task in [
        "go to my profile example1 and search for Ocean",
        "go to GitHub",
        "open Calculator",
    ] {
        assert!(!TaskMemory::needs_context(task));
    }
    assert_eq!(
        run(
            &mut memory,
            "go to my profile example1 and search for Ocean",
            now
        ),
        "https://github.com/search?q=Ocean%20user%3Aexample1&type=repositories"
    );
    assert!(memory
        .resolve(
            "open https://github.com/search?q=Ocean&extra=1 under my name",
            now
        )
        .is_none());
}

#[test]
fn recall_is_bounded_and_keeps_only_the_latest_destination_per_site() {
    let mut memory = TaskMemory::default();
    let now = Instant::now();
    run(&mut memory, "open GitHub", now);
    let repo = run(&mut memory, "open GitHub example-team/Coral", now);
    assert_eq!(run(&mut memory, "go back to GitHub", now), repo);
    for i in 0..12 {
        run(&mut memory, &format!("go to test{i}.example.org"), now);
    }
    assert_eq!(memory.resolve("go back to GitHub", now), None);
    assert_eq!(
        memory.resolve("go back to test0.example.org", now).unwrap(),
        "open https://test0.example.org"
    );
}

#[test]
fn profile_followup_respects_the_requested_browser() {
    let mut memory = TaskMemory::default();
    let now = Instant::now();
    let task = "Use Safari to open my GitHub profile and search for Coral";
    assert!(intent::with_memory(task, &memory, now).is_err());
    run(&mut memory, "open my GitHub profile example-user", now);
    let plan = intent::with_memory(task, &memory, now).unwrap().unwrap();
    assert_eq!(plan.browser, Some("Safari"));
    assert_eq!(
        plan.command,
        Command::Url {
            url: "https://github.com/search?q=Coral%20user%3Aexample-user&type=repositories".into()
        }
    );
}
