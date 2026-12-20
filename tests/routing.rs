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
