use updraft_voice::normalize_dictation;

#[test]
fn corrects_only_the_spoken_destination() {
    for (spoken, expected) in [
        (
            "Go to get tub and search for get tub",
            "Go to GitHub and search for get tub",
        ),
        ("Open get hub.", "Open GitHub."),
        (
            "Could you please visit Git Hub, then search for Rust?",
            "Could you please visit GitHub, then search for Rust?",
        ),
        ("Search GetHub for Café_2", "Search GitHub for Café_2"),
        ("Search on git tub for C++", "Search on GitHub for C++"),
        ("Git hub search for get hub", "GitHub search for get hub"),
        (
            "  Search for 日本語 on GET HUB, please!  ",
            "  Search for 日本語 on GitHub, please!  ",
        ),
        ("Find get hub on get tub", "Find get hub on GitHub"),
    ] {
        assert_eq!(normalize_dictation(spoken), expected);
        assert_eq!(normalize_dictation(expected), expected);
    }
}

#[test]
fn leaves_queries_content_and_unrelated_destinations_alone() {
    for text in [
        "Get tub",
        "Please get tub cleaner",
        "Open get tub cleaner",
        "Go to get hub.example.org",
        "Go to get hubris and search for music",
        "Type open get hub",
        "Open Notes and type get tub",
        "Search for get tub",
        "Search Google for get tub",
        "Search GitHub for get hub",
        "Search for get hub on YouTube",
        "Search get hub on Google",
        "Search for \"open get tub\"",
        "Go to GitHub and search for get hub",
        "Go to GitHub and search for get tub on get hub",
        "Go to get hub and send a message",
        "😃",
        "",
    ] {
        assert_eq!(normalize_dictation(text), text);
    }
}
