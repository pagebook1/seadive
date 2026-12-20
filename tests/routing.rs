//! Count direct actions with no desktop or network access.
use updraft_app::intent::plan;
use updraft_protocol::Command;

#[test]
fn common_requests_take_one_native_action() {
    let requests = [
        "Open Calculator",
        "Search YouTube for jazz",
        "Open Chrome and go to YouTube and search for jazz",
        "Open Safari and search for healthy recipes",
        "Go to YouTube and look up ocean waves",
        "Search Google Maps for Central Park",
        "Look up solar eclipse on Wikipedia",
        "Open Gmail drafts",
        "Open YouTube subscriptions",
        "Would you mind opening Voice Memos?",
        "Search PyPI for pandas",
        "Please pull up Google Calendar",
        "Use Firefox to search DuckDuckGo for local museums",
        "Open my default browser and go to example.org",
        "Switch to Apple Music",
        "Find cats on YouTube",
    ];
    for task in requests {
        let result = plan(task).unwrap_or_else(|| panic!("unexpected planner call for {task}"));
        assert!(matches!(
            result.command,
            Command::Url { .. } | Command::Open { .. }
        ));
    }
}

#[test]
fn instructions_that_need_context_keep_the_planner() {
    for task in [
        "Open Notes and summarize the latest note",
        "Search GitHub for desktop assistants and compare the top three",
        "Search Google for open source editors and give me the best ones",
        "Search for the selected text",
        "Go to YouTube and play the first result",
        "Open my bank and send money",
        "Find the receipt in my email",
        "Open Safari and search for my password",
        "Look up my current location",
        "Search Google Drive for contracts",
    ] {
        assert_eq!(plan(task), None, "{task}");
    }
}

#[test]
fn chrome_tab_intent_and_page_local_work() {
    use updraft_app::intent::{page_interaction, tab_mode, TabMode};
    for (task, mode) in [
        (
            "In the current Chrome tab, search YouTube for dolphins",
            TabMode::Current,
        ),
        (
            "Search YouTube for dolphins in my current Chrome tab",
            TabMode::Current,
        ),
        (
            "Use a new Chrome tab to search YouTube for dolphins",
            TabMode::New,
        ),
        (
            "In Google Chrome, search YouTube for dolphins",
            TabMode::Auto,
        ),
    ] {
        let action = plan(task).unwrap_or_else(|| panic!("{task}"));
        assert_eq!(action.browser, Some("Google Chrome"));
        assert_eq!(tab_mode(task), mode);
        assert_eq!(
            action.command,
            Command::Url {
                url: "https://www.youtube.com/results?search_query=dolphins".into()
            }
        );
    }
    for task in [
        "In Chrome, search for the logo",
        "In the current Chrome tab, search for dolphins",
        "In Chrome, edit the heading on this page",
        "In Google Chrome, create another design variation",
    ] {
        assert!(page_interaction(task));
        assert!(plan(task).is_none());
    }
    assert!(plan("search for dolphins").is_some());
    assert_eq!(
        tab_mode("Search Google for a new chrome tab"),
        TabMode::Auto
    );
}

#[test]
fn trending_chart_navigation_and_topic_research_are_distinct() {
    for task in [
        "Go to youtube.com and look for the trending videos.",
        "In Chrome, search YouTube for trending videos",
        "open YouTube trending",
        "look for trending videos on YouTube",
        "Go to YouTube and show me what's trending",
    ] {
        assert_eq!(
            plan(task).unwrap_or_else(|| panic!("{task}")).command,
            Command::Url {
                url: "https://charts.youtube.com/charts/TrendingVideos".into()
            }
        );
    }
    for task in [
        "search YouTube for trending fishing videos",
        "Search for YouTube and give me the trending ones",
        "Find trending fishing vlogs on YouTube",
        "In the current Chrome tab, compare three fishing videos on YouTube",
    ] {
        assert!(plan(task).is_none(), "{task}");
        assert!(!updraft_app::intent::page_interaction(task), "{task}");
    }
    assert!(plan("open YouTube and look for trending videos and play the first one").is_none());
}

#[test]
fn explicit_tab_requests_and_keyboard_aliases() {
    use updraft_app::intent::{creates_browser_surface, tab_mode, TabMode};
    for task in [
        "Search YouTube for dolphins in a new tab in Chrome",
        "Use a new Google Chrome tab to search YouTube for dolphins",
    ] {
        assert_eq!(tab_mode(task), TabMode::New);
        assert_eq!(plan(task).unwrap().browser, Some("Google Chrome"));
    }
    for combo in ["cmd+t", "Command + N", "meta+shift+t", "super+n"] {
        assert!(creates_browser_surface(combo));
    }
    for combo in ["t", "cmd+left", "cmd+l", "cmd+shift+]", "n"] {
        assert!(!creates_browser_surface(combo));
    }
}
