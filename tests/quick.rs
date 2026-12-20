#[path = "../app/src/quick.rs"]
mod quick;
use quick::{resolve, Quick};

fn url(input: &str, expected: &str) {
    assert_eq!(resolve(input), Some(Quick::Url(expected.into())), "{input}");
}

#[test]
fn github_single_navigation() {
    for input in [
        "go to github and search for ocean_v2",
        "Please open GitHub.com, and search for ocean_v2.",
        "search GitHub for ocean_v2",
        "SEARCH ocean_v2 ON GitHub",
        "Search for ocean_v2 on GitHub.",
        "GitHub search ocean_v2",
        "github.com search for ocean_v2",
        "go to github.com then search ocean_v2",
        "Can you please go to Git Hub, and then search for ocean_v2?",
        "Could you open https://github.com/ and search ocean_v2, please?",
        "Visit GitHub, search for ocean_v2.",
        "Search GitHub ocean_v2",
        "search on GitHub for ocean_v2",
        "find ocean_v2 on GitHub",
        "look for ocean_v2 on github.com",
    ] {
        url(input, "https://github.com/search?q=ocean_v2");
    }
    url(
        "Go to Git Hub and search for Ocean v2.",
        "https://github.com/search?q=Ocean%20v2",
    );
    url("search X on GitHub", "https://github.com/search?q=X");
}

#[test]
fn github_repositories_require_an_explicit_site() {
    for input in [
        "GitHub Rust-Lang/Rust_1.2",
        "open GitHub Rust-Lang/Rust_1.2",
        "go to GitHub repo Rust-Lang/Rust_1.2",
        "Open Rust-Lang/Rust_1.2 on GitHub",
        "Would you open the GitHub repository Rust-Lang/Rust_1.2?",
        "github.com/Rust-Lang/Rust_1.2",
    ] {
        url(input, "https://github.com/Rust-Lang/Rust_1.2");
    }
    url(
        "search github for Name/Repo",
        "https://github.com/search?q=Name%2FRepo",
    );
}

#[test]
fn pasted_paths_and_explicit_urls_keep_their_suffixes() {
    for target in [
        "github.com/Foo/Bar/blob/main/file.rs#L1",
        "docs.rs/Foo?a=X&b=Y#Z",
        "github.com/search?q=Rust%2B%2B.",
        "github.com?q=Test!",
    ] {
        url(target, &format!("https://{target}"));
    }
    for target in [
        "https://example.org/Foo.",
        "https://example.org/Hello!",
        "https://example.org/What?",
        "https://example.org/path?name=ABC#End.",
    ] {
        url(target, target);
        url(&format!("open {target}"), target);
    }
    url("Navigate to GitHub.", "https://github.com");
    assert_eq!(
        resolve("Could you please open Notes?"),
        Some(Quick::App("Notes".into()))
    );
}

#[test]
fn queries_are_one_encoded_parameter() {
    url(
        "search Stack Overflow for C++ & café/?#=100%",
        "https://stackoverflow.com/search?q=C%2B%2B%20%26%20caf%C3%A9%2F%3F%23%3D100%25",
    );
    url(
        "search YouTube for 音楽",
        "https://www.youtube.com/results?search_query=%E9%9F%B3%E6%A5%BD",
    );
    url(
        "look up Rust on crates.io",
        "https://crates.io/search?q=Rust",
    );
    for input in [
        "look up weather in Tokyo",
        "search the web for weather in Tokyo",
        "search for weather in Tokyo",
        "search Google for weather in Tokyo",
    ] {
        url(
            input,
            "https://www.google.com/search?q=weather%20in%20Tokyo",
        );
    }
}

#[test]
fn destinations_are_explicit() {
    for input in [
        "github.com",
        "https://github.com",
        "open github.com",
        "go to GitHub.",
        "open https://github.com",
    ] {
        url(input, "https://github.com");
    }
    url("open Reddit", "https://www.reddit.com");
    url(
        "go to docs.rs/Foo?a=X&b=Y#Z",
        "https://docs.rs/Foo?a=X&b=Y#Z",
    );
    for (input, name) in [
        ("Open Spotify.", "Spotify"),
        ("launch chrome", "Google Chrome"),
        ("start Safari", "Safari"),
        ("open system settings", "System Settings"),
    ] {
        assert_eq!(resolve(input), Some(Quick::App(name.into())));
    }
}

#[test]
fn incomplete_unknown_or_multi_step_requests_fall_through() {
    for input in [
        "",
        "open",
        "notes.md",
        "open Mystery",
        "launch -a",
        "go to chrome where",
        "open Notes and write a shopping list",
        "go to GitHub and search for",
        "search GitHub for",
        "search for",
        "look up",
        "search on GitHub",
        "search Mystery for Budget",
        "search Budget on Mystery",
        "go to unknown.org and search for Budget",
        "search GitHub for Budget then open it",
        "search for Budget and send it to Dana",
        "look up Budget, click the first result",
        "search GitHub for Budget. Delete it",
        "search for Budget\nopen Notes",
        "search GitHub for Budget on YouTube",
        "search GitHub Budget on YouTube",
        "search my notes for Budget on GitHub",
        "search my mail for Dana",
        "search my notes",
        "search for Budget! Send it to Dana",
        "GitHub search for",
        "github.com search",
        "go to GitHub then search for",
        "open GitHub and then search Budget and copy the link",
        "GitHub search Budget & open it",
        "GitHub search Budget then send it",
        "find my mail",
        "look for my notes",
        "search on my laptop for Budget",
        "open GitHub owner/repo then delete it",
        "open GitHub owner/..",
        "open GitHub owner/a/b",
        "open GitHub bad@owner/repo",
        "open owner/repo",
        "open GitHub repo owner/repo?delete=true",
        "go to unknown.org then search Budget",
        "unknown.org search for Budget",
        "https://github.com.evil.example search for Budget",
    ] {
        assert_eq!(resolve(input), None, "{input}");
    }
}

#[test]
fn unsafe_targets_and_obvious_secrets_fall_through() {
    for input in [
        "open javascript:alert(1)",
        "open file:///etc/passwd",
        "open http://github.com",
        "open https://github.com@other.org",
        "open a:b@example.com",
        "open https://github.com\\@other.org",
        "open https:///github.com",
        "open https://.github.com",
        "open https://a..com",
        "open https://-test.com",
        "open example.com:1234",
        "open https://127.0.0.1",
        "open localhost",
        "open https://example.com/?token=secret",
        "look up my password",
        "search for https://user:pass@example.com",
        "search github for ghp_example",
        "search for sk-example",
        "search for 1234 5678 9012 3456",
        "GitHub search ghp_example",
        "github.com/search?token=hidden",
        "please open GitHub repo Team/github_pat_example",
        "Could you search GitHub for my password?",
    ] {
        assert_eq!(resolve(input), None, "{input}");
    }
}

#[test]
fn conversational_search_preserves_the_query_and_destination() {
    for input in [
        "Please, could you go to YouTube and look up Cats & Dogs?",
        "Would you mind opening YouTube and looking up Cats & Dogs?",
        "Can you pull up YouTube, then find Cats & Dogs for me?",
        "Open up YouTube and look for Cats & Dogs",
        "Head to YouTube and search for Cats & Dogs",
        "Go to YouTube to search for Cats & Dogs",
        "On YouTube, find Cats & Dogs.",
        "Find Cats & Dogs on YouTube",
        "Can you just find me Cats & Dogs on YouTube?",
        "Look up Cats & Dogs in YouTube",
        "Go to YouTube and find me Cats & Dogs",
        "Launch my browser and find Cats & Dogs on YouTube",
        "Open the browser, then visit YouTube and look up Cats & Dogs",
    ] {
        url(
            input,
            "https://www.youtube.com/results?search_query=Cats%20%26%20Dogs",
        );
    }
    url(
        "Go to GitHub and look up Ocean_v2",
        "https://github.com/search?q=Ocean_v2",
    );
    url(
        "Open my default browser and navigate to https://example.org/Hello!",
        "https://example.org/Hello!",
    );
}

#[test]
fn direct_destinations_and_site_specific_searches() {
    for (input, expected) in [
        (
            "Take me to my Gmail inbox",
            "https://mail.google.com/mail/#inbox",
        ),
        ("Open Google Calendar", "https://calendar.google.com"),
        ("Pull up Google Docs", "https://docs.google.com"),
        (
            "Go to GitHub notifications",
            "https://github.com/notifications",
        ),
        (
            "Open YouTube subscriptions",
            "https://www.youtube.com/feed/subscriptions",
        ),
        (
            "Search Google Maps for cafés",
            "https://www.google.com/maps/search/?api=1&query=caf%C3%A9s",
        ),
        (
            "Find Central Park on Google Maps",
            "https://www.google.com/maps/search/?api=1&query=Central%20Park",
        ),
        (
            "Look up Rust on DuckDuckGo",
            "https://duckduckgo.com/?q=Rust",
        ),
        (
            "Visit Bing and find C++",
            "https://www.bing.com/search?q=C%2B%2B",
        ),
        (
            "Search PyPI for pyTest",
            "https://pypi.org/search/?q=pyTest",
        ),
        (
            "Go to MDN and look up CSS Grid",
            "https://developer.mozilla.org/en-US/search?q=CSS%20Grid",
        ),
    ] {
        url(input, expected);
    }
}

#[test]
fn common_app_aliases_and_focus_requests() {
    for (input, name) in [
        (
            "Could you bring up the Calculator app for me?",
            "Calculator",
        ),
        ("Please switch to VS Code", "Visual Studio Code"),
        ("Launch Apple Music", "Music"),
        ("Open up System Preferences", "System Settings"),
        ("Would you mind opening Voice Memos?", "Voice Memos"),
        ("Open Numbers", "Numbers"),
        ("Start up Keynote", "Keynote"),
        ("Open Edge", "Microsoft Edge"),
    ] {
        assert_eq!(resolve(input), Some(Quick::App(name.into())), "{input}");
    }
}

#[test]
fn private_context_extra_steps_and_explicit_browser_do_not_become_searches() {
    for input in [
        "Go to YouTube and find my playlist",
        "Look up my calendar",
        "Search for a receipt in Mail",
        "Search for a receipt in my inbox",
        "Search for a receipt in Gmail",
        "Search Google Drive for quarterly projections",
        "Search Google Drive",
        "Search on Google Maps",
        "Search Google Chrome for cats",
        "Open YouTube and find cats & play",
        "Search Google Docs for the contract",
        "Look up the selected text",
        "Look up the contents of the clipboard",
        "Find my private notes on GitHub",
        "Look up the current page",
        "Look up this file",
        "Go to GitHub and find it",
        "Open YouTube and look up cats then play the first one",
        "Go to GitHub and look up Rust before opening Notes",
        "On YouTube, find Rust & click the first result",
        "Search YouTube for cats in Chrome",
        "Search YouTube for cats using Safari",
        "Open Firefox and visit YouTube",
        "Launch Chrome and search for Rust",
        "Open my browser and start Notes",
        "Open my browser and go to github.com then send a message",
        "Go to unknown.org and look up cats",
        "Open mybank.example and find payment history",
        "Switch to mystery app",
        "Would you mind opening Notes and adding a reminder?",
        "Find Rust on YouTube and Reddit",
        "Go to YouTube and look up",
        "Please go to GitHub and find",
    ] {
        assert_eq!(resolve(input), None, "{input}");
    }
}
